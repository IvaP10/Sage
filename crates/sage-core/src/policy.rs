use std::path::{Component, Path};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::domain::{Action, ActionProposal, TrustClass};
use crate::error::{CoreError, CoreResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Safe,
    Sensitive,
    Consequential,
    Destructive,
    Privileged,
    Prohibited,
}

/// Text insertion and control activation need a fresh user decision even if
/// a future task contract includes broad app-control authority.
pub fn requires_explicit_user_approval(action: &Action, scoped: bool, risk: RiskLevel) -> bool {
    matches!(
        action,
        Action::SearchMemories { .. } | Action::RememberMemory { .. } | Action::UpdateMemory { .. } | Action::ForgetMemory { .. }
            | Action::CreateSchedule { .. }
            | Action::OrganizeFolder { .. }
            | Action::SaveDevicePreference { .. }
            | Action::ForgetDevicePreference { .. }
            | Action::ShareWithCompanion { .. }
            | Action::ShareWithDevice { .. }
            | Action::OpenLocalItem { .. }
            | Action::InsertDocumentImage { .. }
            | Action::SetEditorLineWrap { .. }
            | Action::WatchBrowserDownload { .. }
            | Action::WatchEditor { .. }
            | Action::ShowPdfMatch { .. }
            | Action::ComposeImagePdf { .. }
            | Action::ReadImageText { .. }
            | Action::SaveWorkSession { .. }
            | Action::InspectFileActivity { .. }
            | Action::ResearchPublic { .. }
            | Action::MergePdfDocuments { .. }
            | Action::ExportPdfTables { .. }
            | Action::ReviewDocumentCollection { .. }
            | Action::InspectModelConnections {}
            | Action::SelectModelConnection { .. }
            | Action::SearchConversations { .. }
            | Action::UpdateConversation { .. }
            | Action::TypeText { .. }
            | Action::ChangeSetting { .. }
            | Action::EditApplication { .. }
            | Action::ControlApplicationWindow { .. }
            | Action::InspectApplication { .. }
            | Action::InspectBrowserPage {}
            | Action::InspectBrowserForm {}
            | Action::FillBrowserForm { .. }
            | Action::SearchBrowserPage { .. }
            | Action::FindBrowserText { .. }
            | Action::ActivateBrowserControl { .. }
            | Action::ActivateApplicationControl { .. }
            | Action::SetApplicationToggle { .. }
    ) || !scoped
        || risk >= RiskLevel::Destructive
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow {
        risk: RiskLevel,
    },
    RequireApproval {
        risk: RiskLevel,
        explanation: String,
        digest: String,
    },
    Deny {
        risk: RiskLevel,
        reason: String,
    },
}

impl PolicyDecision {
    pub fn risk(&self) -> RiskLevel {
        match self {
            Self::Allow { risk } | Self::RequireApproval { risk, .. } | Self::Deny { risk, .. } => {
                *risk
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct PolicyContext {
    pub task_request: String,
    pub has_fresh_native_authentication: bool,
    pub is_recovery_attempt: bool,
}

#[derive(Debug, Default)]
pub struct PolicyEngine;

impl PolicyEngine {
    pub fn evaluate(
        &self,
        proposal: &ActionProposal,
        context: &PolicyContext,
    ) -> CoreResult<PolicyDecision> {
        self.validate_schema_constraints(proposal)?;

        if proposal.provenance.trust == TrustClass::UntrustedExternalContent {
            return Ok(PolicyDecision::Deny {
                risk: RiskLevel::Prohibited,
                reason: "external content cannot directly propose executable actions".into(),
            });
        }

        if let Some(reason) = prohibited_reason(&proposal.action) {
            return Ok(PolicyDecision::Deny {
                risk: RiskLevel::Prohibited,
                reason,
            });
        }

        if routine_opening(&proposal.action) && proposal.metadata.contains_key("streamed_prefix") {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "The voice request is still arriving. Opening an app before the request is complete needs your approval.".into(),
                digest: approval_digest(proposal)?,
            });
        }

        if matches!(proposal.action, Action::ResearchPublic { .. }) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Consequential,
                explanation: crate::public_research::approval(&proposal.action)?,
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::InspectBrowserPage {}) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Consequential,
                explanation: "Read the active paired page's visible text and controls for this task. This does not click, type, submit, navigate or grant access to other pages.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if crate::browser_form::is_form(&proposal.action) {
            let risk = if matches!(proposal.action, Action::InspectBrowserForm {}) {
                RiskLevel::Sensitive
            } else {
                RiskLevel::Consequential
            };
            return Ok(PolicyDecision::RequireApproval {
                risk,
                explanation: if matches!(proposal.action, Action::InspectBrowserForm {}) {
                    "Review the current paired form.".into()
                } else {
                    "Approve entry of the listed answers.".into()
                },
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::WatchBrowserDownload { .. }) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "Allow Sage to watch this specific Chrome download and check its destination file metadata.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::WatchEditor { .. }) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "Review visible text in the exact editor below while it is focused. Sage uses the selected local model and shows suggestions in this chat.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::ShowPdfMatch { .. }) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "Search the PDF and display the specified match in Sage.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if crate::pdf_assembly::supports(&proposal.action) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "Read the listed sources in order and create a verified PDF at the reviewed location.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::ExportPdfTables { .. }) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "Read the reviewed PDF and create a new workbook at the reviewed path.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::ReviewDocumentCollection { .. }) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "Read the listed local documents and save one new cited review at the shown path.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if proposal.action.sharing_request().is_some() {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Consequential,
                explanation: if crate::airdrop::prepared(proposal) {
                    "Approve the exact item below. AirDrop opens its system picker so you can choose the recipient.".into()
                } else { "Approve the exact item and paired device below. The receiver reviews the offer before Sage releases any content.".into() },
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action,Action::CreateSchedule { .. }) {
            return Ok(PolicyDecision::RequireApproval {
                risk:RiskLevel::Consequential,
                explanation:"Authorize the future instructions, folder access, expiry and run limit shown. This schedule can run while you are away.".into(),
                digest:approval_digest(proposal)?,
            });
        }
        if let Action::OrganizeFolder { organization } = &proposal.action {
            let topic_review = crate::folder_organization::is_live_topic_review(proposal);
            return Ok(PolicyDecision::RequireApproval {
                risk: if topic_review { RiskLevel::Sensitive } else { classify(&proposal.action) },
                explanation: if topic_review && organization.downloaded_rename.is_some() {
                    "Review reading completed downloads from this Chrome session and topic excerpts from the selected folder. A separate approval covers the exact rename.".into()
                } else if topic_review {
                    "Approve reading eligible documents in this folder with the selected local model to prepare their proposed moves.".into()
                } else if organization.preview {
                    "Inspect this folder and show the proposed organization.".into()
                } else if crate::folder_organization::applies_retained_preview(proposal) {
                    "Approve the exact moves from the preview. Sage checks that the plan still matches and records each change for Undo.".into()
                } else {
                    "Authorize the grouping rule for this folder and run. Moves stay inside the folder and are recorded for Undo.".into()
                },
                digest: approval_digest(proposal)?,
            });
        }
        if crate::memory_control::is_control(&proposal.action) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "Authorize only this scoped memory operation. Saved facts remain untrusted reference data and do not grant access, device trust or approval exemptions. Correcting or forgetting revokes readers and ends this management run.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if crate::model_control::is_control(&proposal.action) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: if matches!(proposal.action, Action::InspectModelConnections {}) {
                    "Read saved model connection metadata. Credentials remain private and no connection is tested."
                } else { "Save the model selection shown for future requests. Any later provider data release requires its own authorization." }.into(),
                digest: approval_digest(proposal)?,
            });
        }
        if crate::device_control::is_control(&proposal.action) && !crate::device_control::is_read(&proposal.action) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "Apply only the saved device preference change shown. Names and defaults do not pair a device, share content or authorize remote control.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if crate::conversation_control::is_control(&proposal.action) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: if matches!(proposal.action, Action::SearchConversations { include_messages:true, .. }) {
                    "Search titles and eligible message text for the reviewed query, excluding retired context. Return a bounded metadata page; message text is not returned or authorized for another use."
                } else if matches!(proposal.action, Action::SearchConversations { .. }) {
                    "Read a bounded page of conversation titles and pin/archive flags. This does not read messages or grant access to conversation content."
                } else {
                    "Apply only the conversation metadata changes shown. Messages are retained, and changed records require a fresh review."
                }.into(),
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::InspectApplication { .. }) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Consequential,
                explanation: "Read the named foreground application's visible controls for this task. The snapshot stays in this task; this does not click, type, switch apps or grant continuing observation.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::FindApplicationCapabilities { .. })
            && (!crate::application_capabilities::requests_lookup(&context.task_request)
                || proposal.metadata.contains_key("streamed_prefix"))
        {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Safe,
                explanation: "Look up matching declarations and verified controls for installed apps.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::SaveWorkSession { .. }) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "Store this reviewed working session in Sage's encrypted history. Reopening its files and links requires a fresh review.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::InspectFileActivity { .. }) {
            if crate::file_activity::explicitly_scoped(proposal) {
                return Ok(PolicyDecision::Allow { risk:RiskLevel::Safe });
            }
            return Ok(PolicyDecision::RequireApproval {
                risk:RiskLevel::Sensitive,
                explanation:"Review the exact date range and folder for the local activity report.".into(),
                digest:approval_digest(proposal)?,
            });
        }
        if crate::session_restore::historical_tab(proposal) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "Reopen this exact address from the recorded working session.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::ReadImageText { .. }) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Sensitive,
                explanation: "Read this image with on-device text recognition.".into(),
                digest: approval_digest(proposal)?,
            });
        }
        if matches!(proposal.action, Action::TypeText { .. }) {
            return Ok(PolicyDecision::RequireApproval {
                risk: RiskLevel::Consequential,
                explanation: "This inserts the exact text shown below into a focused application field. The application may react to the change; approval applies once to this signed app, field binding and text.".into(),
                digest: approval_digest(proposal)?,
            });
        }

        let risk = classify(&proposal.action);
        match risk {
            RiskLevel::Safe => Ok(PolicyDecision::Allow { risk }),
            RiskLevel::Sensitive if context.has_fresh_native_authentication => {
                Ok(PolicyDecision::Allow { risk })
            }
            RiskLevel::Sensitive => Ok(PolicyDecision::RequireApproval {
                risk,
                explanation: "This action accesses private local data and needs a fresh, scoped authorization.".into(),
                digest: approval_digest(proposal)?,
            }),
            RiskLevel::Consequential => Ok(PolicyDecision::RequireApproval {
                risk,
                explanation: "This action can affect another person, service, or external system.".into(),
                digest: approval_digest(proposal)?,
            }),
            RiskLevel::Destructive => Ok(PolicyDecision::RequireApproval {
                risk,
                explanation: "This action can remove or overwrite user data. Approval applies once to the exact resource shown.".into(),
                digest: approval_digest(proposal)?,
            }),
            RiskLevel::Privileged => Ok(PolicyDecision::RequireApproval {
                risk,
                explanation: "This action requires a narrowly scoped privileged operation and native device authentication.".into(),
                digest: approval_digest(proposal)?,
            }),
            RiskLevel::Prohibited => Ok(PolicyDecision::Deny {
                risk,
                reason: "operation is prohibited by policy".into(),
            }),
        }
    }

    fn validate_schema_constraints(&self, proposal: &ActionProposal) -> CoreResult<()> {
        if proposal.target_resource.trim().is_empty() {
            return Err(CoreError::InvalidAction(
                "target_resource must not be empty".into(),
            ));
        }

        match &proposal.action {
            Action::TypeText { text, .. } if text.len() > 1_000_000 => Err(
                CoreError::InvalidAction("typed text exceeds the one-megabyte limit".into()),
            ),
            Action::WriteFile { content, .. } if content.len() > 16 * 1024 * 1024 => Err(
                CoreError::InvalidAction("file write exceeds the 16-megabyte action limit".into()),
            ),
            Action::RunCommand {
                timeout_seconds, ..
            } if *timeout_seconds == 0 || *timeout_seconds > 300 => Err(CoreError::InvalidAction(
                "command timeout must be between 1 and 300 seconds".into(),
            )),
            _ => Ok(()),
        }
    }
}

/// Opening an installed, identity-checked app or one validated public browser
/// destination is routine task scope. It grants no page inspection, arbitrary
/// UI control, submission, purchase, file access or continuing observation.
pub(crate) fn routine_opening(action: &Action) -> bool {
    matches!(
        action,
        Action::OpenApplication { .. }
            | Action::OpenUserFolder { .. }
            | Action::OpenBrowserTab { .. }
            | Action::OpenConversation { .. }
    )
}

pub fn classify(action: &Action) -> RiskLevel {
    if let Action::OrganizeFolder { organization } = action {
        return if organization.preview { RiskLevel::Sensitive } else { RiskLevel::Consequential };
    }
    match action {
        Action::SearchMemories { .. } | Action::RememberMemory { .. } | Action::UpdateMemory { .. } | Action::ForgetMemory { .. } => RiskLevel::Sensitive,
        Action::InspectDevicePreferences {} => RiskLevel::Safe,
        Action::FindApplicationCapabilities { .. } => RiskLevel::Safe,
        Action::SaveWorkSession { .. } => RiskLevel::Sensitive,
        Action::InspectFileActivity { .. } => RiskLevel::Sensitive,
        Action::InspectStoredData {} => RiskLevel::Safe,
        Action::DisableSageFeature { .. } => RiskLevel::Safe,
        Action::SaveDevicePreference { .. } | Action::ForgetDevicePreference { .. } => RiskLevel::Sensitive,
        Action::ShareWithCompanion { .. } | Action::ShareWithDevice { .. } => RiskLevel::Consequential,
        Action::CreateSchedule { .. } => RiskLevel::Consequential,
        Action::InspectModelConnections {} | Action::SelectModelConnection { .. } => RiskLevel::Sensitive,
        Action::SearchConversations { .. } | Action::UpdateConversation { .. } => RiskLevel::Sensitive,
        Action::CloseApplication { .. } => RiskLevel::Consequential,
        Action::AskUser { .. }
        | Action::OpenApplication { .. }
        | Action::OpenUserFolder { .. }
        | Action::OpenBrowserTab { .. }
        | Action::OpenConversation { .. } => RiskLevel::Safe,
        Action::ReadFile { .. }
        | Action::ReadImageText { .. }
        | Action::ListDirectory { .. }
        | Action::SearchFiles { .. }
        | Action::CopyFile { .. }
        | Action::CompareFiles { .. }
        | Action::WaitForCondition { .. } => RiskLevel::Sensitive,
        Action::WriteFile {
            overwrite: true, ..
        }
        | Action::DeleteFile { .. }
        | Action::MoveFile { .. } => RiskLevel::Destructive,
        Action::ChangeSetting { .. }
            if crate::system_audio::AudioRequest::from_action(action).is_ok() =>
        {
            RiskLevel::Consequential
        }
        Action::InstallApplication { .. } | Action::ChangeSetting { .. } => RiskLevel::Privileged,
        // UI gestures can commit an external effect, even if a model calls
        // them non-sensitive. Closing an app may discard unsaved user work.
        _ => RiskLevel::Consequential,
    }
}

pub(crate) fn prohibited_reason(action: &Action) -> Option<String> {
    match action {
        Action::RunCommand { program, args, .. } => {
            let executable = Path::new(program)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(program)
                .to_ascii_lowercase();
            let is_shell = matches!(executable.as_str(), "sh" | "bash" | "zsh" | "fish");
            if is_shell {
                return Some(
                    "general-purpose shell interpreters are not valid structured command actions"
                        .into(),
                );
            }
            if args.iter().any(|arg| arg.contains('\0')) {
                return Some("command arguments may not contain NUL bytes".into());
            }
            None
        }
        Action::ReadFile { path, .. }
        | Action::ReadImageText { path }
        | Action::ListDirectory { path, .. }
        | Action::OpenLocalItem { path, .. }
        | Action::WriteFile { path, .. }
        | Action::DeleteFile { path }
        | Action::CreateFolder { path }
        | Action::UploadFile { path, .. }
        | Action::ShareWithCompanion {
            content: crate::companion_devices::CompanionContent::File { path }, ..
        }
        | Action::ShareWithDevice {
            content: crate::companion_devices::CompanionContent::File { path }, ..
        } => protected_path_reason(path),
        Action::SearchFiles { root, .. } => protected_path_reason(root),
        Action::OrganizeFolder { organization } => protected_path_reason(&organization.root),
        Action::ShowPdfMatch { path: Some(path), .. } => protected_path_reason(path),
        Action::ComposeImagePdf { images, destination } => images.paths().unwrap_or_default().iter()
            .find_map(|path| protected_path_reason(path)).or_else(|| protected_path_reason(destination)),
        Action::MergePdfDocuments { documents, destination } => documents.iter()
            .chain(std::iter::once(destination)).find_map(|path| protected_path_reason(path)),
        Action::ExportPdfTables { source, destination } => source.iter().chain(destination)
            .find_map(|path| protected_path_reason(path)),
        Action::ReviewDocumentCollection { review } => review.folder.iter().chain(&review.destination)
            .find_map(|path| protected_path_reason(path)),
        Action::CopyFile {
            source,
            destination,
        } => protected_path_reason(source).or_else(|| protected_path_reason(destination)),
        Action::CompareFiles { first, second } => {
            protected_path_reason(first).or_else(|| protected_path_reason(second))
        }
        Action::MoveFile {
            source,
            destination,
        } => protected_path_reason(source).or_else(|| protected_path_reason(destination)),
        _ => None,
    }
}

pub(crate) fn protected_path_reason(path: &Path) -> Option<String> {
    let protected = [
        ".ssh",
        "Library/Application Support/Sage",
        "AppData/Local/Sage",
        ".local/share/sage",
        ".gnupg",
        ".aws",
        ".azure",
        ".config/gcloud",
        "Library/Keychains",
        "AppData/Roaming/Microsoft/Credentials",
    ];
    let normalized = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => value.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    protected
        .iter()
        .find(|candidate| normalized.contains(**candidate))
        .map(|candidate| {
            format!("direct access to protected credential path '{candidate}' is prohibited")
        })
}

pub fn approval_digest(proposal: &ActionProposal) -> CoreResult<String> {
    let canonical = serde_json::to_vec(proposal)?;
    Ok(format!("{:x}", Sha256::digest(canonical)))
}

pub fn prepared_preview(proposal: &ActionProposal) -> CoreResult<String> {
    if matches!(proposal.action, Action::SaveWorkSession { .. }) { return crate::workspace_capture::preview(proposal); }
    if matches!(proposal.action, Action::InspectFileActivity { .. }) { return crate::file_activity::preview(proposal); }
    if crate::browser_form::is_form(&proposal.action) { return crate::browser_form::preview(proposal); }
    if matches!(proposal.action, Action::OrganizeFolder { .. }) {
        return crate::folder_organization::preview(proposal);
    }
    if crate::memory_control::is_control(&proposal.action) { return crate::memory_control::preview(proposal); }
    if crate::device_control::is_control(&proposal.action) { return crate::device_control::preview(proposal); }
    if proposal.action.sharing_request().is_some() { return crate::companion_share::preview(proposal); }
    if matches!(proposal.action,Action::CreateSchedule { .. }) {return crate::schedule_control::preview(proposal);}
    if crate::model_control::is_control(&proposal.action) { return crate::model_control::preview(proposal); }
    if matches!(proposal.action,Action::OpenConversation { .. }) { return crate::conversation_navigation::preview(proposal); }
    if matches!(proposal.action, Action::OpenLocalItem { .. }) { return crate::local_item_open::preview(proposal); }
    if matches!(proposal.action, Action::InsertDocumentImage { .. }) { return crate::document_image::preview(proposal); }
    if matches!(proposal.action, Action::SetEditorLineWrap { .. }) { return crate::editor_line_wrap::preview(proposal); }
    if matches!(proposal.action, Action::WatchBrowserDownload { .. }) { return crate::browser_download::preview(proposal); }
    if matches!(proposal.action, Action::WatchEditor { .. }) { return crate::editor_watch::preview(proposal); }
    if matches!(proposal.action, Action::ShowPdfMatch { .. }) { return crate::pdf_navigation::preview(proposal); }
    if crate::pdf_assembly::supports(&proposal.action) { return crate::pdf_assembly::preview(proposal); }
    if matches!(proposal.action, Action::ExportPdfTables { .. }) { return crate::pdf_tables::preview(proposal); }
    if matches!(proposal.action, Action::ReviewDocumentCollection { .. }) { return crate::document_review::preview(proposal); }
    if crate::conversation_control::is_control(&proposal.action) {
        return crate::conversation_control::preview(proposal);
    }
    if matches!(proposal.action, Action::ControlApplicationWindow { .. }) {
        let anchor = crate::application_window::WindowAnchor::from_proposal(proposal)?;
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        return Ok(format!(
            "{}\nApplication: {}\nWindow: {}",
            anchor.operation.label(),
            target.identifier,
            anchor.window_title
        ));
    }
    if matches!(proposal.action, Action::ChangeSetting { .. }) {
        use crate::system_audio::AudioRequest;
        let anchor = crate::system_audio::AudioAnchor::from_proposal(proposal)?;
        return Ok(match AudioRequest::from_action(&proposal.action)? {
            AudioRequest::Muted(muted) => format!(
                "{} default output on {}",
                if muted { "Mute" } else { "Unmute" },
                anchor.before.name
            ),
            AudioRequest::Volume(_) | AudioRequest::Delta(_) => format!(
                "Set default output volume on {}: {:.2}% → {:.2}%{}",
                anchor.before.name,
                anchor.before.peak_percent().unwrap_or_default(),
                anchor.expected.peak_percent().unwrap_or_default(),
                if anchor.before.mutes.iter().any(|v| v.value) {
                    " (output is currently muted)"
                } else {
                    ""
                }
            ),
        });
    }
    if matches!(proposal.action, Action::EditApplication { .. }) {
        let anchor = crate::application_edit::EditingAnchor::from_proposal(proposal)?;
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        return Ok(format!(
            "{}\nApplication: {}\nWindow: {}\nTarget: {}{}",
            anchor.operation.label(),
            target.identifier,
            anchor.window_title,
            anchor.label,
            anchor
                .before
                .document_url
                .as_deref()
                .map(|url| format!("\nDocument: {url}"))
                .unwrap_or_default()
        ));
    }
    if let Action::SearchFiles {
        root,
        query,
        max_results,
        filter,
    } = &proposal.action
    {
        if let Some(filter) = filter.as_ref()
            && filter.origin == Some(crate::execution::search::FileOrigin::Screenshot)
            && let Some(window) = &filter.timestamp
        {
            let depth = if filter.top_level { "This folder only" } else { "Includes eligible subfolders" };
            return Ok(format!(
                "Find saved screenshots in {}\nCreated from {} until {}\n{depth}\nMaximum results {}\nSage reads file metadata for this search.",
                root.display(), window.from.to_rfc3339(), window.before.to_rfc3339(), max_results,
            ));
        }
        let query = if query.is_empty() { "Metadata only".to_owned() } else { serde_json::to_string(query)? };
        let filter = filter.as_ref().map(serde_json::to_string).transpose()?
            .map(|encoded| format!("\nFile filters: {encoded}")).unwrap_or_default();
        return Ok(format!(
            "Search files under {}\nQuery: {}{}\nMaximum results: {}\nThe scan is bounded, skips protected credential paths and does not follow symlinks. Matching excerpts are untrusted local content; provider disclosure requires its own approval.",
            root.display(),
            query,
            filter,
            max_results,
        ));
    }
    if let Action::CompareFiles { first, second } = &proposal.action {
        let before = |key: &str, label: &str| -> CoreResult<crate::contracts::FileIdentity> {
            let value = proposal.metadata.get(key).ok_or_else(|| {
                CoreError::PermissionRequired(format!("{label} identity is unavailable"))
            })?;
            let identity: Option<crate::contracts::FileIdentity> = serde_json::from_str(value)?;
            identity
                .filter(|identity| !identity.directory)
                .ok_or_else(|| {
                    CoreError::PermissionRequired(format!("{label} is not a regular file"))
                })
        };
        let first_identity = before("file_source_precondition", "First comparison target")?;
        let second_identity = before("file_precondition", "Second comparison target")?;
        let first_sha = proposal
            .metadata
            .get("file_sha256")
            .filter(|value| crate::features::valid_lower_hex_digest(value))
            .ok_or_else(|| {
                CoreError::PermissionRequired("First file fingerprint is unavailable".into())
            })?;
        let second_sha = proposal
            .metadata
            .get("file_second_sha256")
            .filter(|value| crate::features::valid_lower_hex_digest(value))
            .ok_or_else(|| {
                CoreError::PermissionRequired("Second file fingerprint is unavailable".into())
            })?;
        return Ok(format!(
            "Compare file contents\nFirst: {} ({} bytes, SHA-256 {})\nSecond: {} ({} bytes, SHA-256 {})\nOnly the comparison result and hashes are returned",
            first.display(),
            first_identity.size,
            first_sha,
            second.display(),
            second_identity.size,
            second_sha,
        ));
    }
    if let Action::CopyFile {
        source,
        destination,
    } = &proposal.action
    {
        let before: Option<crate::contracts::FileIdentity> = proposal
            .metadata
            .get("file_source_precondition")
            .and_then(|value| serde_json::from_str(value).ok())
            .ok_or_else(|| {
                CoreError::PermissionRequired("Copy source identity is unavailable".into())
            })?;
        let before = before
            .filter(|identity| !identity.directory)
            .ok_or_else(|| CoreError::PermissionRequired("Copy source is not a file".into()))?;
        let digest = proposal
            .metadata
            .get("file_sha256")
            .filter(|value| crate::features::valid_lower_hex_digest(value))
            .ok_or_else(|| {
                CoreError::PermissionRequired("Copy source fingerprint is unavailable".into())
            })?;
        return Ok(format!(
            "Copy file {} to {}\nSize: {} bytes\nSHA-256: {}\nExisting destinations are never overwritten",
            source.display(),
            destination.display(),
            before.size,
            digest,
        ));
    }
    if let Action::MoveFile {
        source,
        destination,
    } = &proposal.action
    {
        let before: Option<crate::contracts::FileIdentity> = proposal
            .metadata
            .get("file_source_precondition")
            .and_then(|value| serde_json::from_str(value).ok())
            .ok_or_else(|| {
                CoreError::PermissionRequired("Move source identity is unavailable".into())
            })?;
        let before = before
            .filter(|identity| !identity.directory)
            .ok_or_else(|| CoreError::PermissionRequired("Move source is not a file".into()))?;
        let digest = proposal
            .metadata
            .get("file_sha256")
            .filter(|value| crate::features::valid_lower_hex_digest(value))
            .ok_or_else(|| {
                CoreError::PermissionRequired("Move source fingerprint is unavailable".into())
            })?;
        return Ok(format!(
            "Move file {} to {}\nSize: {} bytes\nSHA-256: {}\nThe destination must remain absent; an existing file will never be replaced",
            source.display(),
            destination.display(),
            before.size,
            digest,
        ));
    }
    if let Action::DeleteFile { path } = &proposal.action {
        let before: Option<crate::contracts::FileIdentity> = proposal
            .metadata
            .get("file_precondition")
            .and_then(|value| serde_json::from_str(value).ok())
            .ok_or_else(|| {
                CoreError::PermissionRequired("Delete target identity is unavailable".into())
            })?;
        let before = before
            .filter(|identity| !identity.directory)
            .ok_or_else(|| CoreError::PermissionRequired("Delete target is not a file".into()))?;
        let digest = proposal
            .metadata
            .get("file_sha256")
            .filter(|value| crate::features::valid_lower_hex_digest(value))
            .ok_or_else(|| {
                CoreError::PermissionRequired("Delete target fingerprint is unavailable".into())
            })?;
        return Ok(format!(
            "Delete file {}\nSize: {} bytes\nSHA-256: {}\nPrivate undo copy: available for 24 hours",
            path.display(),
            before.size,
            digest,
        ));
    }
    if let Action::OpenBrowserTab { url, .. } = &proposal.action {
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        let origin = crate::browser_launch::resource_origin(url)
            .map_err(|_| CoreError::PermissionRequired("Browser URL is invalid".into()))?;
        if proposal.target_resource != origin {
            return Err(CoreError::PermissionRequired(
                "Browser approval target differs from the requested URL origin".into(),
            ));
        }
        return Ok(format!(
            "Open one new Chrome tab\nURL: {url}\nBundle: {}\nSigner: {}\nCode identity: {}\nThe Chrome companion creates one tab and verifies its exact address. Sage does not inspect the previously paired page or claim the destination content loaded.",
            target.bundle_path, target.signer, target.code_digest
        ));
    }
    if matches!(proposal.action, Action::CloseApplication { .. }) {
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        let anchor = crate::application_target::ApplicationCloseAnchor::from_proposal(proposal)?;
        return Ok(format!(
            "Quit {} normally\nBundle: {}\nProcess: {}\nSigner: {}\nUnsaved-document prompts remain open. Sage will not force quit or discard changes.",
            target.identifier, target.bundle_path, anchor.process_id, target.signer
        ));
    }
    if matches!(
        proposal.action,
        Action::OpenApplication { .. } | Action::InspectApplication { .. }
    ) {
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        return Ok(format!(
            "{} {}\nBundle: {}\nSigner: {}\nCode identity: {}",
            if matches!(proposal.action, Action::InspectApplication { .. }) {
                "Read visible controls in"
            } else {
                "Open"
            },
            target.identifier,
            target.bundle_path,
            target.signer,
            target.code_digest
        ));
    }
    if let Action::OpenUserFolder { folder, .. } = &proposal.action {
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        return Ok(format!(
            "Open the {folder:?} folder in Finder\nBundle: {}\nSigner: {}\nCode identity: {}",
            target.bundle_path, target.signer, target.code_digest
        ));
    }
    if let Action::SetApplicationControl {
        value,
        system_fingerprint,
        control_id,
        ..
    } = &proposal.action
    {
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        let label = proposal
            .metadata
            .get("capability_label")
            .filter(|label| !label.trim().is_empty() && label.len() <= 256)
            .ok_or_else(|| {
                CoreError::PermissionRequired(
                    "The learned control label is unavailable for approval".into(),
                )
            })?;
        return Ok(format!(
            "Set {label} to {} in {}\nBundle: {}\nSigner: {}\nCode identity: {}\nControl identity: {}",
            serde_json::to_string(value)?,
            target.identifier,
            target.bundle_path,
            target.signer,
            system_fingerprint,
            control_id,
        ));
    }
    if let Action::SetApplicationToggle {
        selector, value, ..
    } = &proposal.action
    {
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        let anchor = crate::application_target::ApplicationToggleAnchor::from_proposal(proposal)?;
        if proposal.target_resource != target.identifier {
            return Err(CoreError::PermissionRequired(
                "Native toggle resource changed".into(),
            ));
        }
        return Ok(format!(
            "Bring {} forward and set {} labeled {} to {}\nWindow: {}\nBundle: {}\nSigner: {}\nCode identity: {}\nProcess: {}\nWindow binding: {}\nControl binding: {}\nThe application handler runs once and may change data or cause external effects. A Boolean readback verifies only this control's value, not a website or service commitment.",
            target.identifier,
            selector.role.as_deref().unwrap_or("toggle"),
            serde_json::to_string(&selector.label)?,
            if *value { "on" } else { "off" },
            serde_json::to_string(&anchor.window_title)?,
            target.bundle_path,
            target.signer,
            target.code_digest,
            anchor.process_id,
            anchor.window_id,
            anchor.control_id,
        ));
    }
    if let Action::ActivateApplicationControl {
        selector,
        expected_selector,
        expected_visible,
        ..
    } = &proposal.action
    {
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        let anchor =
            crate::application_target::ApplicationActivationAnchor::from_proposal(proposal)?;
        if proposal.target_resource != target.identifier {
            return Err(CoreError::PermissionRequired(
                "Native activation resource changed".into(),
            ));
        }
        return Ok(format!(
            "Bring {} forward and activate {} labeled {}\nWindow: {}\nBundle: {}\nSigner: {}\nCode identity: {}\nProcess: {}\nWindow binding: {}\nControl binding: {}\nVerify {} labeled {} becomes {}.\nThis activates the application's handler once and may change data or cause external effects. UI visibility does not verify a send, purchase, deletion or other external commitment.",
            target.identifier,
            selector.role.as_deref().unwrap_or("control"),
            serde_json::to_string(&selector.label)?,
            serde_json::to_string(&anchor.window_title)?,
            target.bundle_path,
            target.signer,
            target.code_digest,
            anchor.process_id,
            anchor.window_id,
            anchor.control_id,
            expected_selector.role.as_deref().unwrap_or("element"),
            serde_json::to_string(&expected_selector.label)?,
            if *expected_visible {
                "visible"
            } else {
                "hidden"
            },
        ));
    }
    if let Action::TypeText { text, .. } = &proposal.action {
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        let anchor: crate::application_target::ApplicationTextEntryAnchor = serde_json::from_str(
            proposal
                .metadata
                .get("application_text_entry_anchor")
                .ok_or_else(|| {
                    CoreError::PermissionRequired(
                        "Focused text-entry binding is unavailable".into(),
                    )
                })?,
        )?;
        anchor.validate()?;
        if anchor.process_id == 0
            || proposal.target_resource != target.identifier
            || anchor.selection_edit != crate::plan_bindings::verified_insertion(proposal)
            || anchor.expected_selection_location
                != anchor.selection_location + text.encode_utf16().count() as u64
        {
            return Err(CoreError::PermissionRequired(
                "Focused text-entry approval does not match the prepared app and selection".into(),
            ));
        }
        if anchor.selection_edit {
            let window = anchor.window_title.as_ref().map(|title| format!(" in the window {title:?}")).unwrap_or_default();
            return Ok(format!(
                "Insert the verified text at the cursor in the focused {} labeled {}{} in {}\nText: {}\nApproval binds this exact text, cursor, existing value and signed application. The app may react to the insertion.",
                anchor.role.replace('_', " "),
                anchor.label,
                window,
                target.identifier,
                serde_json::to_string(text)?
            ));
        }
        return Ok(format!(
            "Enter text in the focused {} labeled {} in {}\nText: {}\nApproval binds the existing value's digest, cursor position, signed app identity and this exact text. The application may react to the change and cause external effects. Readback verifies the field and cursor only.",
            anchor.role.replace('_', " "),
            anchor.label,
            target.identifier,
            serde_json::to_string(text)?
        ));
    }
    if let Action::SetBrowserControl { selector, value } = &proposal.action {
        let target: crate::browser_target::BrowserTarget =
            serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(|| {
                CoreError::PermissionRequired("Paired browser target is unavailable".into())
            })?)?;
        target.validate()?;
        if proposal.target_resource != target.origin {
            return Err(CoreError::PermissionRequired(
                "Browser approval target differs from the paired tab".into(),
            ));
        }
        let role = selector.role.as_deref().unwrap_or("control");
        let label = selector.label.as_deref().unwrap_or("unlabeled control");
        return Ok(format!(
            "Set the {role} labeled {label} to {value} in the active paired browser tab\nOrigin: {}\nThe page handler may cause website effects; Sage will verify the control state afterward.",
            target.origin
        ));
    }
    if let Action::FillBrowserField { selector, text } = &proposal.action {
        let target: crate::browser_target::BrowserTarget =
            serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(|| {
                CoreError::PermissionRequired("Paired browser target is unavailable".into())
            })?)?;
        target.validate()?;
        if proposal.target_resource != target.origin {
            return Err(CoreError::PermissionRequired(
                "Browser approval target differs from the paired tab".into(),
            ));
        }
        let role = selector.role.as_deref().unwrap_or("textbox");
        let label = selector.label.as_deref().unwrap_or("unlabeled field");
        return Ok(format!(
            "Enter text in the {role} labeled {label} in the active paired browser tab\nOrigin: {}\nText: {}\nSage will not invoke form submission; page handlers may cause website effects.",
            target.origin,
            serde_json::to_string(text)?
        ));
    }
    if let Action::SelectBrowserOption {
        selector,
        option_label,
    } = &proposal.action
    {
        let target: crate::browser_target::BrowserTarget =
            serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(|| {
                CoreError::PermissionRequired("Paired browser target is unavailable".into())
            })?)?;
        target.validate()?;
        if proposal.target_resource != target.origin {
            return Err(CoreError::PermissionRequired(
                "Browser approval target differs from the paired tab".into(),
            ));
        }
        let label = selector.label.as_deref().unwrap_or("unlabeled dropdown");
        return Ok(format!(
            "Select the option {} in the dropdown labeled {} in the active paired browser tab\nOrigin: {}\nSage will not invoke form submission; page handlers may cause website effects.",
            serde_json::to_string(option_label)?,
            label,
            target.origin
        ));
    }
    if let Action::ActivateBrowserControl {
        selector,
        expected_selector,
        expected_visible,
    } = &proposal.action
    {
        let target: crate::browser_target::BrowserTarget =
            serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(|| {
                CoreError::PermissionRequired("Paired browser target is unavailable".into())
            })?)?;
        target.validate()?;
        crate::browser_target::BrowserActivationAnchor::from_proposal(proposal)?;
        if proposal.target_resource != target.origin {
            return Err(CoreError::PermissionRequired(
                "Browser approval target differs from the paired tab".into(),
            ));
        }
        return Ok(format!(
            "Activate the {} labeled {} in the active paired browser tab\nOrigin: {}\nExpected UI change: the {} labeled {} becomes {}.\nThe page handler may submit information, change website data, or cause other external effects. Visibility verifies only the UI change; website commitments require separate evidence.",
            selector.role.as_deref().unwrap_or("control"),
            serde_json::to_string(selector.label.as_deref().unwrap_or("unlabeled"))?,
            target.origin,
            expected_selector.role.as_deref().unwrap_or("element"),
            serde_json::to_string(expected_selector.label.as_deref().unwrap_or("unlabeled"))?,
            if *expected_visible {
                "visible"
            } else {
                "hidden"
            },
        ));
    }
    if let Action::SearchBrowserPage { query, selector } = &proposal.action {
        let destination = crate::browser_target::search_destination(proposal)?;
        return Ok(format!(
            "Search this page\nField: {}\nQuery: {query}\nURL: {destination}",
            selector.label.as_deref().unwrap_or("Search")
        ));
    }
    if let Action::FindBrowserText { query } = &proposal.action {
        let target: crate::browser_target::BrowserTarget =
            serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(|| {
                CoreError::PermissionRequired("Paired browser target is unavailable".into())
            })?)?;
        target.validate()?;
        if proposal.target_resource != target.origin {
            return Err(CoreError::PermissionRequired(
                "Browser approval target differs from the paired tab".into(),
            ));
        }
        return Ok(format!(
            "Find visible text on the active paired page\nQuery: {query}\nOrigin: {}\nSage will select a matching phrase if present and verify the result without returning surrounding page text.",
            target.origin
        ));
    }
    if let Action::FollowBrowserLink { selector } = &proposal.action {
        let target: crate::browser_target::BrowserTarget =
            serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(|| {
                CoreError::PermissionRequired("Paired browser target is unavailable".into())
            })?)?;
        target.validate()?;
        let destination = proposal.metadata.get("browser_link_url").ok_or_else(|| {
            CoreError::PermissionRequired("Prepared link destination is unavailable".into())
        })?;
        let parsed = url::Url::parse(destination).map_err(|_| {
            CoreError::PermissionRequired("Prepared link destination is invalid".into())
        })?;
        if proposal.target_resource != target.origin
            || destination.len() > 4096
            || parsed.origin().ascii_serialization() != target.origin
            || !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || parsed.as_str() != destination
            || destination == target.url.as_str()
        {
            return Err(CoreError::PermissionRequired(
                "Prepared link destination differs from the paired page".into(),
            ));
        }
        return Ok(format!(
            "Follow the visible link labeled {} in the active paired browser tab\nOrigin: {}\nDestination: {}\nThe page handler may cause website effects; Sage does not submit forms or open a new tab.",
            selector.label.as_deref().unwrap_or("unlabeled link"),
            target.origin,
            destination
        ));
    }
    if let Action::ScrollBrowserPage { direction, pixels } = &proposal.action {
        let target: crate::browser_target::BrowserTarget =
            serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(|| {
                CoreError::PermissionRequired("Paired browser target is unavailable".into())
            })?)?;
        target.validate()?;
        if proposal.target_resource != target.origin {
            return Err(CoreError::PermissionRequired(
                "Browser approval target differs from the paired tab".into(),
            ));
        }
        let start_y = proposal
            .metadata
            .get("browser_scroll_start_y")
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite() && (0.0..=10_000_000.0).contains(value))
            .ok_or_else(|| {
                CoreError::PermissionRequired(
                    "Prepared browser scroll position is unavailable".into(),
                )
            })?;
        let direction = match direction {
            crate::domain::BrowserScrollDirection::Up => "up",
            crate::domain::BrowserScrollDirection::Down => "down",
        };
        return Ok(format!(
            "Scroll the active paired browser page {direction} by {pixels} pixels\nOrigin: {}\nPrepared vertical position: {start_y:.1}\nPage scroll handlers may run and load content; Sage will verify the position in the same document.",
            target.origin
        ));
    }
    if let Action::BrowserTabControl { operation } = &proposal.action {
        let target: crate::browser_target::BrowserTarget =
            serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(|| {
                CoreError::PermissionRequired("Paired browser target is unavailable".into())
            })?)?;
        target.validate()?;
        if proposal.target_resource != target.origin {
            return Err(CoreError::PermissionRequired(
                "Browser approval target differs from the paired tab".into(),
            ));
        }
        let before: crate::domain::BrowserTabState = serde_json::from_str(
            proposal
                .metadata
                .get("browser_tab_control_before")
                .ok_or_else(|| {
                    CoreError::PermissionRequired(
                        "Prepared browser tab state is unavailable".into(),
                    )
                })?,
        )?;
        let after: crate::domain::BrowserTabState = serde_json::from_str(
            proposal
                .metadata
                .get("browser_tab_control_after")
                .ok_or_else(|| {
                    CoreError::PermissionRequired(
                        "Expected browser tab state is unavailable".into(),
                    )
                })?,
        )?;
        if operation.expected_state(&before).as_ref() != Some(&after) {
            return Err(CoreError::PermissionRequired(
                "Browser tab state changed during preparation".into(),
            ));
        }
        return Ok(format!(
            "{}\nActive tab origin: {}\nCurrent state: {:?}\nExpected state: {:?}",
            operation.label(),
            target.origin,
            before,
            after
        ));
    }
    if let Action::ReadFile { path, max_bytes } = &proposal.action
        && proposal.metadata.contains_key("procedure_stream_output")
    {
        let channel = proposal
            .metadata
            .get("procedure_stream_channel_id")
            .filter(|channel| !channel.trim().is_empty() && channel.len() <= 96)
            .ok_or_else(|| {
                CoreError::PermissionRequired(
                    "The streamed file output has no exact channel for approval".into(),
                )
            })?;
        let consumer = proposal
            .metadata
            .get("procedure_stream_consumer_node")
            .filter(|node| !node.trim().is_empty() && node.len() <= 96)
            .ok_or_else(|| {
                CoreError::PermissionRequired(
                    "The streamed file output has no exact consumer for approval".into(),
                )
            })?;
        let output_port = proposal
            .metadata
            .get("procedure_stream_output")
            .filter(|port| !port.trim().is_empty() && port.len() <= 96)
            .ok_or_else(|| {
                CoreError::PermissionRequired(
                    "The streamed file output has no exact port for approval".into(),
                )
            })?;
        let maximum_bytes = proposal
            .metadata
            .get("procedure_stream_max_bytes")
            .and_then(|bytes| bytes.parse::<u64>().ok())
            .filter(|bytes| (1..=*max_bytes).contains(bytes))
            .ok_or_else(|| {
                CoreError::PermissionRequired(
                    "The streamed file output has no valid byte limit for approval".into(),
                )
            })?;
        return Ok(format!(
            "Read {} and stream its bytes to procedure node {consumer}\nOutput port: {output_port}\nChannel: {channel}\nMaximum stream size: {maximum_bytes} bytes",
            path.display(),
        ));
    }
    if let Action::WriteFile {
        path,
        content,
        overwrite,
    } = &proposal.action
        && proposal.metadata.contains_key("procedure_stream_input")
    {
        let channel = proposal
            .metadata
            .get("procedure_stream_channel_id")
            .filter(|channel| !channel.trim().is_empty() && channel.len() <= 96)
            .ok_or_else(|| {
                CoreError::PermissionRequired(
                    "The streamed file input has no exact channel for approval".into(),
                )
            })?;
        let source = proposal
            .metadata
            .get("procedure_stream_producer_node")
            .filter(|source| !source.trim().is_empty() && source.len() <= 96)
            .ok_or_else(|| {
                CoreError::PermissionRequired(
                    "The streamed file input has no exact producer for approval".into(),
                )
            })?;
        let maximum_bytes = proposal
            .metadata
            .get("procedure_stream_max_bytes")
            .and_then(|bytes| bytes.parse::<u64>().ok())
            .filter(|bytes| (1..=crate::execution::files::MAX_BYTES).contains(bytes))
            .ok_or_else(|| {
                CoreError::PermissionRequired(
                    "The streamed file input has no valid byte limit for approval".into(),
                )
            })?;
        if !content.is_empty()
            || proposal
                .metadata
                .get("procedure_stream_node")
                .map(String::as_str)
                != Some("true")
            || proposal
                .metadata
                .get("procedure_stream_input")
                .map(String::as_str)
                != Some("content")
        {
            return Err(CoreError::InvalidAction(
                "Streamed file preview does not match its content input".into(),
            ));
        }
        return Ok(format!(
            "{} {}\nInput: procedure node {source}, channel {channel}\nMaximum stream size: {maximum_bytes} bytes",
            if *overwrite { "Replace" } else { "Create" },
            path.display(),
        ));
    }
    action_preview(&proposal.action)
}

pub fn action_preview(action: &Action) -> CoreResult<String> {
    let preview = match action {
        Action::WriteFile {
            path,
            content,
            overwrite,
        } => format!(
            "{} {}\n\n{}",
            if *overwrite { "Replace" } else { "Create" },
            path.display(),
            crate::redaction::redact_for_persistence(content)
        ),
        Action::ReadFile { path, max_bytes } => format!(
            "Read {} (up to {} bytes). Provider disclosure requires a separate decision.",
            path.display(),
            max_bytes
        ),
        Action::ReadImageText { path } => format!(
            "Recognize text in {} using the local image reader. This approval covers one image up to 16 MiB.",
            path.display()
        ),
        Action::ListDirectory {
            path, page_size, ..
        } => format!(
            "List names and types in {} (up to {} entries per page). File contents are read separately; provider disclosure requires a separate decision.",
            path.display(),
            page_size
        ),
        _ => serde_json::to_string_pretty(action)?,
    };
    if preview.len() > 1_100_000 {
        return Err(CoreError::PermissionRequired(
            "Prepared preview exceeds the approval surface; split the action into smaller changes"
                .into(),
        ));
    }
    Ok(preview)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use uuid::Uuid;

    use crate::domain::{Action, ActionProposal, ExpectedOutcome, Provenance};

    use super::*;

    fn proposal(action: Action) -> ActionProposal {
        ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            action,
            expected_outcome: ExpectedOutcome::UserAnswered,
            target_resource: "test".into(),
            provenance: Provenance::model(Vec::new()),
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn routine_opening_needs_no_second_decision_but_external_content_is_not_authority() {
        let context = PolicyContext {
            task_request: "open Music and play a song".into(),
            has_fresh_native_authentication: false,
            is_recovery_attempt: false,
        };
        for action in [
            Action::OpenApplication {
                application: "com.apple.Music".into(),
            },
            Action::OpenUserFolder {
                application: "com.apple.finder".into(),
                folder: crate::domain::UserFolder::Downloads,
            },
            Action::OpenBrowserTab {
                application: "com.google.Chrome".into(),
                url: "https://music.apple.com/".into(),
                new_window: false,
            },
        ] {
            let mut proposal = proposal(action);
            assert!(matches!(
                PolicyEngine.evaluate(&proposal, &context).unwrap(),
                PolicyDecision::Allow {
                    risk: RiskLevel::Safe
                }
            ));
            assert!(!requires_explicit_user_approval(
                &proposal.action,
                true,
                RiskLevel::Safe
            ));
            proposal
                .metadata
                .insert("streamed_prefix".into(), "1".into());
            assert!(matches!(
                PolicyEngine.evaluate(&proposal, &context).unwrap(),
                PolicyDecision::RequireApproval { .. }
            ));
            proposal.provenance =
                Provenance::external(crate::domain::ProvenanceSource::Browser, "page");
            assert!(matches!(
                PolicyEngine.evaluate(&proposal, &context).unwrap(),
                PolicyDecision::Deny { .. }
            ));
        }
        for action in [
            Action::DeleteFile {
                path: "/tmp/document.txt".into(),
            },
            Action::TypeText {
                application: "com.apple.Music".into(),
                selector: None,
                text: "submit".into(),
                sensitive: false,
            },
        ] {
            assert!(!routine_opening(&action));
            assert!(matches!(
                PolicyEngine.evaluate(&proposal(action), &context).unwrap(),
                PolicyDecision::RequireApproval { .. }
            ));
        }
    }

    #[test]
    fn focused_native_text_entry_always_requires_explicit_approval() {
        let action = Action::TypeText {
            application: "com.example.Editor".into(),
            selector: None,
            text: "approved text".into(),
            sensitive: false,
        };
        assert!(requires_explicit_user_approval(
            &action,
            true,
            RiskLevel::Consequential
        ));
        assert!(requires_explicit_user_approval(
            &action,
            false,
            RiskLevel::Consequential
        ));
        assert!(!requires_explicit_user_approval(
            &Action::AskUser {
                question: "?".into()
            },
            true,
            RiskLevel::Safe
        ));
    }

    #[test]
    fn shell_commands_are_prohibited_below_the_model() {
        let proposal = proposal(Action::RunCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo unsafe".into()],
            working_directory: None,
            network: false,
            timeout_seconds: 10,
        });
        let decision = PolicyEngine
            .evaluate(
                &proposal,
                &PolicyContext {
                    task_request: "run a command".into(),
                    has_fresh_native_authentication: false,
                    is_recovery_attempt: false,
                },
            )
            .unwrap();
        assert!(matches!(decision, PolicyDecision::Deny { .. }));
    }

    #[test]
    fn browser_field_approval_binds_origin_and_shows_exact_text() {
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "document-1".into(),
            navigation_generation: 1,
            origin: "https://example.com".into(),
            url: "https://example.com/form".into(),
        };
        let text = "Requested form text\nsecond line";
        let mut proposal = proposal(Action::FillBrowserField {
            selector: crate::domain::ElementSelector {
                role: Some("textbox".into()),
                label: Some("Message".into()),
                automation_id: None,
                browser_selector: None,
            },
            text: text.into(),
        });
        proposal.target_resource = target.origin.clone();
        proposal.metadata.insert(
            "browser_target".into(),
            serde_json::to_string(&target).unwrap(),
        );

        let preview = prepared_preview(&proposal).unwrap();
        assert!(preview.contains("Origin: https://example.com"));
        assert!(preview.contains(&serde_json::to_string(text).unwrap()));
        assert!(preview.contains("will not invoke form submission"));

        proposal.target_resource = "https://other.example".into();
        assert!(prepared_preview(&proposal).is_err());
    }

    #[test]
    fn browser_select_approval_binds_origin_and_exact_option() {
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "document-1".into(),
            navigation_generation: 1,
            origin: "https://example.com".into(),
            url: "https://example.com/form".into(),
        };
        let mut proposal = proposal(Action::SelectBrowserOption {
            selector: crate::domain::ElementSelector {
                role: Some("combobox".into()),
                label: Some("Country".into()),
                automation_id: None,
                browser_selector: None,
            },
            option_label: "United States".into(),
        });
        proposal.target_resource = target.origin.clone();
        proposal.metadata.insert(
            "browser_target".into(),
            serde_json::to_string(&target).unwrap(),
        );
        let preview = prepared_preview(&proposal).unwrap();
        assert!(preview.contains("Origin: https://example.com"));
        assert!(preview.contains("United States"));
        assert!(preview.contains("will not invoke form submission"));
        proposal.target_resource = "https://other.example".into();
        assert!(prepared_preview(&proposal).is_err());
    }

    #[test]
    fn browser_link_approval_shows_bound_same_origin_destination() {
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "document-1".into(),
            navigation_generation: 1,
            origin: "https://example.com".into(),
            url: "https://example.com/start".into(),
        };
        let mut proposal = proposal(Action::FollowBrowserLink {
            selector: crate::domain::ElementSelector {
                role: Some("link".into()),
                label: Some("Application deadline".into()),
                automation_id: None,
                browser_selector: None,
            },
        });
        proposal.target_resource = target.origin.clone();
        proposal.metadata.insert(
            "browser_target".into(),
            serde_json::to_string(&target).unwrap(),
        );
        proposal.metadata.insert(
            "browser_link_url".into(),
            "https://example.com/deadlines".into(),
        );
        let preview = prepared_preview(&proposal).unwrap();
        assert!(preview.contains("Application deadline"));
        assert!(preview.contains("Destination: https://example.com/deadlines"));
        assert!(preview.contains("does not submit forms"));
        proposal
            .metadata
            .insert("browser_link_url".into(), "https://other.example/".into());
        assert!(prepared_preview(&proposal).is_err());
    }

    #[test]
    fn browser_activation_approval_binds_node_and_ui_transition_even_with_scoped_authority() {
        let selector = |role: &str, label: &str| crate::domain::ElementSelector {
            role: Some(role.into()),
            label: Some(label.into()),
            automation_id: None,
            browser_selector: None,
        };
        let mut proposal = proposal(Action::ActivateBrowserControl {
            selector: selector("button", "Preferences"),
            expected_selector: selector("dialog", "Settings"),
            expected_visible: true,
        });
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "document-1".into(),
            navigation_generation: 1,
            origin: "https://example.com".into(),
            url: "https://example.com/editor".into(),
        };
        let mut anchor = crate::browser_target::BrowserActivationAnchor {
            token: uuid::Uuid::new_v4(),
            expires_at_unix_ms: chrono::Utc::now().timestamp_millis() + 120_000,
            before_visible: false,
        };
        proposal.target_resource = target.origin.clone();
        proposal.metadata.insert(
            "browser_target".into(),
            serde_json::to_string(&target).unwrap(),
        );
        proposal.metadata.insert(
            "browser_activation_anchor".into(),
            serde_json::to_string(&anchor).unwrap(),
        );
        let preview = prepared_preview(&proposal).unwrap();
        assert!(preview.contains("Preferences"));
        assert!(preview.contains("Settings"));
        assert!(preview.contains("becomes visible"));
        assert!(preview.contains("Origin: https://example.com"));
        assert!(requires_explicit_user_approval(
            &proposal.action,
            true,
            RiskLevel::Safe
        ));
        let prepared =
            crate::contracts::PreparedAction::new(&proposal, Default::default()).unwrap();
        assert!(
            prepared
                .effects
                .contains(&crate::contracts::Effect::ExternalCommitment)
        );
        assert!(
            prepared
                .effects
                .contains(&crate::contracts::Effect::ReleaseData)
        );
        anchor.token = uuid::Uuid::new_v4();
        proposal.metadata.insert(
            "browser_activation_anchor".into(),
            serde_json::to_string(&anchor).unwrap(),
        );
        assert_ne!(approval_digest(&proposal).unwrap(), prepared.action_digest);
        let mut tampered = prepared;
        tampered.intent.proposal = proposal;
        assert!(tampered.validate().is_err());
    }
}
