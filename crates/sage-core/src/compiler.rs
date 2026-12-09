use serde::{Deserialize, Serialize};

use crate::domain::{Action, ActionProposal, ExecutionDomain};
use crate::error::{CoreError, CoreResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionTier {
    StructuredIntegration,
    Accessibility,
    UserInteraction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImplementationCandidate {
    pub tier: InteractionTier,
    pub executor: ExecutionDomain,
    pub operation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledAction {
    pub proposal: ActionProposal,
    pub candidates: Vec<ImplementationCandidate>,
}

#[derive(Debug, Clone)]
pub struct ExecutorAvailability {
    pub accessibility: bool,
    pub learned_application_control: bool,
    pub native_text_entry: bool,
    pub native_editing: bool,
    pub native_window_control: bool,
    pub local_item_opening: bool,
    pub open_document_image: bool,
    pub editor_line_wrap: bool,
    pub pdf_navigation: bool,
    pub image_pdf: bool,
    pub image_text: bool,
    pub pdf_merge: bool,
    pub pdf_tables: bool,
    pub editor_watch: bool,
    pub native_activation: bool,
    pub native_toggle: bool,
    pub browser_tab_opening: bool,
    pub browser_download_watch: bool,
    pub browser_form_continuation: bool,
    pub native_inspection: bool,
    pub application_capabilities: bool,
    pub conversation_navigation: bool,
    pub browser_dom: bool,
}

impl Default for ExecutorAvailability {
    fn default() -> Self {
        Self {
            accessibility: true,
            learned_application_control: false,
            native_text_entry: false,
            native_editing: false,
            native_window_control: false,
            local_item_opening: false,
            open_document_image: false,
            editor_line_wrap: false,
            pdf_navigation: false,
            image_pdf: false,
            image_text: false,
            pdf_merge: false,
            pdf_tables: false,
            editor_watch: false,
            native_activation: false,
            native_toggle: false,
            browser_tab_opening: false,
            browser_download_watch: false,
            browser_form_continuation: false,
            native_inspection: false,
            application_capabilities: false,
            conversation_navigation: false,
            browser_dom: true,
        }
    }
}

#[derive(Debug, Default)]
pub struct ActionCompiler;

impl ActionCompiler {
    /// Availability-only review. No executable CompiledAction escapes this
    /// check; runtime compilation still requires freshly materialized inputs.
    pub(crate) fn validate_template(
        &self,
        mut proposal: ActionProposal,
        availability: &ExecutorAvailability,
    ) -> CoreResult<()> {
        crate::plan_bindings::clear_materialized_content(&mut proposal)?;
        proposal.metadata.remove(crate::plan_bindings::RECIPE_KEY);
        proposal.metadata.remove(crate::plan_bindings::PATH_RECIPE_KEY);
        self.compile(proposal, availability).map(|_| ())
    }

    pub fn compile(
        &self,
        proposal: ActionProposal,
        availability: &ExecutorAvailability,
    ) -> CoreResult<CompiledAction> {
        crate::plan_bindings::validate_materialized(&proposal)?;
        crate::features::validate_enabled(&proposal.action)?;
        if matches!(proposal.action, Action::ReadDocuments { .. }) {
            return Err(CoreError::InvalidAction(
                "Resolve the document set into individual scoped reads before compilation".into(),
            ));
        }
        if matches!(proposal.action, Action::RestoreWorkSession { .. }) {
            return Err(CoreError::InvalidAction(
                "Resolve the working session into individual opens before compilation".into(),
            ));
        }
        if matches!(proposal.action, Action::ControlApplicationWindow { .. })
            && !availability.native_window_control
        {
            return Err(CoreError::ExecutorUnavailable(
                "The native client has not negotiated window control".into(),
            ));
        }
        if matches!(proposal.action, Action::EditApplication { .. }) && !availability.native_editing
        {
            return Err(CoreError::ExecutorUnavailable(
                "The connected native client has not negotiated standard editing support".into(),
            ));
        }
        if matches!(proposal.action, Action::OpenLocalItem { .. }) && !availability.local_item_opening {
            return Err(CoreError::ExecutorUnavailable(
                "Opening a local item needs a compatible native client with Accessibility allowed".into(),
            ));
        }
        if matches!(proposal.action, Action::ShowPdfMatch { .. }) && !availability.pdf_navigation {
            return Err(CoreError::ExecutorUnavailable(
                "Connect a compatible Sage macOS client to show a PDF passage".into(),
            ));
        }
        if matches!(proposal.action, Action::ComposeImagePdf { .. }) && !availability.image_pdf {
            return Err(CoreError::ExecutorUnavailable(
                "The packaged Sage image and PDF worker is unavailable".into(),
            ));
        }
        if matches!(proposal.action, Action::MergePdfDocuments { .. }) && !availability.pdf_merge {
            return Err(CoreError::ExecutorUnavailable(
                "PDF merging needs the packaged Sage document helpers".into(),
            ));
        }
        if matches!(proposal.action, Action::ExportPdfTables { .. }) && !availability.pdf_tables {
            return Err(CoreError::ExecutorUnavailable(
                "PDF table export needs the packaged Sage document helpers".into(),
            ));
        }
        if matches!(proposal.action, Action::ReadImageText { .. }) && !availability.image_text {
            return Err(CoreError::ExecutorUnavailable(
                "The local image text helper is unavailable.".into(),
            ));
        }
        if matches!(proposal.action, Action::WatchEditor { .. }) && !availability.editor_watch {
            return Err(CoreError::ExecutorUnavailable(
                "Editor assistance needs the connected Sage client with Accessibility access.".into(),
            ));
        }
        if matches!(proposal.action, Action::FindApplicationCapabilities { .. }) && !availability.application_capabilities {
            return Err(crate::application_capabilities::unavailable());
        }
        if matches!(
            &proposal.action,
            crate::domain::Action::SetApplicationControl { .. }
        ) && !availability.learned_application_control
        {
            return Err(CoreError::ExecutorUnavailable(
                "The connected native client has not negotiated learned application-control support".into(),
            ));
        }
        if matches!(&proposal.action, crate::domain::Action::TypeText { .. })
            && !availability.native_text_entry
        {
            return Err(CoreError::ExecutorUnavailable(
                "The connected native client has not negotiated focused text-entry support".into(),
            ));
        }
        let mut candidates = Vec::new();
        if matches!(proposal.action, Action::OpenConversation { .. }) && !availability.conversation_navigation {
            return Err(CoreError::ExecutorUnavailable("Conversation navigation requires a connected compatible Sage UI".into()));
        }
        if crate::browser_form::is_form(&proposal.action) && !availability.browser_form_continuation {
            return Err(CoreError::ExecutorUnavailable("Update and pair the Sage Chrome companion to review a form.".into()));
        }
        if matches!(proposal.action, Action::InspectApplication { .. })
            && !availability.native_inspection
        {
            return Err(CoreError::ExecutorUnavailable("Application inspection needs a current Sage client with Accessibility allowed. Review setup.".into()));
        }
        if matches!(proposal.action, Action::OpenBrowserTab { .. })
            && !availability.browser_tab_opening
        {
            return Err(CoreError::ExecutorUnavailable(
                "The Sage Chrome companion is not connected with new-tab support. No URL was sent."
                    .into(),
            ));
        }
        if matches!(proposal.action, Action::WatchBrowserDownload { .. })
            && !availability.browser_download_watch
        {
            return Err(CoreError::ExecutorUnavailable(
                "Connect a compatible Sage Chrome companion and allow Downloads in its options".into(),
            ));
        }
        if matches!(proposal.action, Action::SetApplicationToggle { .. })
            && !availability.native_toggle
        {
            return Err(CoreError::ExecutorUnavailable(
                "The native client has not negotiated toggle control".into(),
            ));
        }
        if matches!(proposal.action, Action::ActivateApplicationControl { .. })
            && !availability.native_activation
        {
            return Err(CoreError::ExecutorUnavailable(
                "The connected native client has not negotiated control activation".into(),
            ));
        }
        match &proposal.action {
            Action::DisableSageFeature { .. } => candidates.push(candidate(
                InteractionTier::StructuredIntegration, ExecutionDomain::Native, "reviewed Sage settings controller",
            )),
            Action::InspectStoredData {} => candidates.push(candidate(
                InteractionTier::StructuredIntegration, ExecutionDomain::Native, "encrypted local data inventory",
            )),
            Action::InspectFileActivity { .. } => candidates.push(candidate(
                InteractionTier::StructuredIntegration, ExecutionDomain::Native, "verified encrypted file activity read",
            )),
            Action::SaveWorkSession { .. } if availability.accessibility => candidates.push(candidate(
                InteractionTier::StructuredIntegration, ExecutionDomain::Native, "reviewed working-session metadata capture",
            )),
            Action::OpenConversation { .. } => candidates.push(candidate(InteractionTier::StructuredIntegration, ExecutionDomain::Native, "exact native Sage conversation navigation")),
            Action::FindApplicationCapabilities { .. } => candidates.push(candidate(
                InteractionTier::StructuredIntegration, ExecutionDomain::Native, "search and recheck installed app declarations and verified controls",
            )),
            Action::ShareWithCompanion { .. } | Action::ShareWithDevice { .. } => candidates.push(candidate(
                InteractionTier::StructuredIntegration, ExecutionDomain::Native, "reviewed device share"
            )),
            Action::SearchMemories { .. } | Action::RememberMemory { .. } | Action::UpdateMemory { .. } | Action::ForgetMemory { .. } => {
                candidates.push(candidate(InteractionTier::StructuredIntegration, ExecutionDomain::Native, "reviewed scoped memory management"));
            }
            Action::InspectDevicePreferences {} | Action::SaveDevicePreference { .. } | Action::ForgetDevicePreference { .. } => {
                candidates.push(candidate(InteractionTier::StructuredIntegration, ExecutionDomain::Native, "reviewed saved device preferences"));
            }
            Action::CreateSchedule { .. } => {
                candidates.push(candidate(InteractionTier::StructuredIntegration,ExecutionDomain::Native,"reviewed background-task authorization"));
            }
            Action::InspectModelConnections {} | Action::SelectModelConnection { .. } => {
                candidates.push(candidate(InteractionTier::StructuredIntegration, ExecutionDomain::Native, "version-bound saved model settings"));
            }
            Action::SearchConversations { .. } | Action::UpdateConversation { .. } => {
                candidates.push(candidate(
                    InteractionTier::StructuredIntegration,
                    ExecutionDomain::Native,
                    "version-bound Sage conversation metadata",
                ));
            }
            Action::ControlApplicationWindow { .. }
                if availability.accessibility && availability.native_window_control =>
            {
                candidates.push(candidate(
                    InteractionTier::Accessibility,
                    ExecutionDomain::Native,
                    "prepared native window minimized state",
                ));
            }
            Action::ChangeSetting { .. } if cfg!(target_os = "macos") => {
                crate::system_audio::AudioRequest::from_action(&proposal.action)?;
                candidates.push(candidate(
                    InteractionTier::StructuredIntegration,
                    ExecutionDomain::Native,
                    "prepared Core Audio output control",
                ));
            }
            Action::EditApplication { .. }
                if availability.accessibility && availability.native_editing =>
            {
                candidates.push(candidate(
                    InteractionTier::Accessibility,
                    ExecutionDomain::Native,
                    "prepared standard native editing operation",
                ))
            }
            Action::NavigateUrl { .. }
            | Action::InspectBrowserPage {}
            | Action::InspectBrowserForm {}
            | Action::FillBrowserForm { .. }
            | Action::SearchBrowserPage { .. }
            | Action::FindBrowserText { .. }
            | Action::SetBrowserControl { .. }
            | Action::FillBrowserField { .. }
            | Action::SelectBrowserOption { .. }
            | Action::FollowBrowserLink { .. }
            | Action::ActivateBrowserControl { .. }
            | Action::ScrollBrowserPage { .. }
            | Action::BrowserTabControl { .. } => {
                if availability.browser_dom {
                    candidates.push(candidate(
                        InteractionTier::StructuredIntegration,
                        ExecutionDomain::Browser,
                        "browser integration",
                    ));
                }
            }
            Action::AskUser { .. } => candidates.push(candidate(
                InteractionTier::UserInteraction,
                ExecutionDomain::UserInteraction,
                "native question",
            )),
            Action::ReadFile { .. }
            | Action::ReadImageText { .. }
            | Action::ListDirectory { .. }
            | Action::SearchFiles { .. }
            | Action::OrganizeFolder { .. }
            | Action::FetchPublic { .. }
            | Action::ResearchPublic { .. }
            | Action::WriteFile { .. }
            | Action::CopyFile { .. }
            | Action::CompareFiles { .. }
            | Action::MoveFile { .. }
            | Action::DeleteFile { .. }
            | Action::CreateFolder { .. }
            | Action::WaitForCondition { .. } => {
                candidates.push(candidate(
                    InteractionTier::StructuredIntegration,
                    ExecutionDomain::Native,
                    "scoped filesystem operation",
                ));
            }
            Action::OpenApplication { .. } | Action::CloseApplication { .. } | Action::InspectApplication { .. }
                if availability.accessibility =>
            {
                candidates.push(candidate(
                    InteractionTier::Accessibility,
                    ExecutionDomain::Native,
                    "identified application",
                ));
            }
            Action::OpenUserFolder { .. } => {
                candidates.push(candidate(
                    InteractionTier::StructuredIntegration,
                    ExecutionDomain::Native,
                    "signed Finder standard-folder opening",
                ));
            }
            Action::InsertDocumentImage { .. } if availability.open_document_image => candidates.push(candidate(
                InteractionTier::StructuredIntegration,
                ExecutionDomain::Native,
                "verify the imported image in the same signed open document",
            )),
            Action::SetEditorLineWrap { .. } if availability.editor_line_wrap => candidates.push(candidate(
                InteractionTier::Accessibility,
                ExecutionDomain::Native,
                "checkable menu command and same-editor layout evidence",
            )),
            Action::OpenLocalItem { .. } => candidates.push(candidate(
                InteractionTier::StructuredIntegration,
                ExecutionDomain::Native,
                "signed application and local item with exact focused-window readback",
            )),
            Action::ShowPdfMatch { .. } => candidates.push(candidate(
                InteractionTier::StructuredIntegration,
                ExecutionDomain::Native,
                "find an exact passage and verify it in the Sage PDF viewer",
            )),
            Action::ComposeImagePdf { .. } => candidates.push(candidate(
                InteractionTier::StructuredIntegration,
                ExecutionDomain::Native,
                "assemble the ordered images and independently verify the PDF before publishing",
            )),
            Action::MergePdfDocuments { .. } => candidates.push(candidate(
                InteractionTier::StructuredIntegration,
                ExecutionDomain::Native,
                "import the ordered PDF pages and independently verify the result before publishing",
            )),
            Action::ExportPdfTables { .. } => candidates.push(candidate(
                InteractionTier::StructuredIntegration,
                ExecutionDomain::Native,
                "inspect PDF table layout, read selectable or scanned cells and verify the workbook",
            )),
            Action::ReviewDocumentCollection { .. } => candidates.push(candidate(
                InteractionTier::StructuredIntegration, ExecutionDomain::Native,
                "read the approved collection and verify the cited review on disk",
            )),
            Action::WatchEditor { .. } => candidates.push(candidate(
                InteractionTier::Accessibility,
                ExecutionDomain::Native,
                "observe one approved editor and check suggestions against the current excerpt",
            )),
            Action::WatchBrowserDownload { .. } => candidates.push(candidate(
                InteractionTier::StructuredIntegration,
                ExecutionDomain::Browser,
                "observe one reviewed Chrome download and verify its destination file",
            )),
            Action::OpenBrowserTab { .. }
                if availability.browser_tab_opening && availability.browser_dom =>
            {
                candidates.push(candidate(
                    InteractionTier::StructuredIntegration,
                    ExecutionDomain::Browser,
                    "open and verify the requested Chrome tab or window through the Sage companion",
                ));
            }
            Action::SetApplicationToggle { .. }
                if availability.accessibility && availability.native_toggle =>
            {
                candidates.push(candidate(
                    InteractionTier::Accessibility,
                    ExecutionDomain::Native,
                    "prepared native checkbox or switch",
                ));
            }
            Action::SetApplicationControl { .. }
                if availability.accessibility && availability.learned_application_control =>
            {
                candidates.push(candidate(
                    InteractionTier::Accessibility,
                    ExecutionDomain::Native,
                    "exact experimentally verified accessibility control",
                ));
            }
            Action::TypeText { .. }
                if availability.accessibility && availability.native_text_entry =>
            {
                candidates.push(candidate(
                    InteractionTier::Accessibility,
                    ExecutionDomain::Native,
                    "focused accessible text field",
                ));
            }
            Action::ActivateApplicationControl { .. }
                if availability.accessibility && availability.native_activation =>
            {
                candidates.push(candidate(
                    InteractionTier::Accessibility,
                    ExecutionDomain::Native,
                    "prepared accessibility control with an independent UI postcondition",
                ));
            }
            // No generic fallback: installed worker binaries are not proof of
            // supported, isolated, independently verifiable operations.
            _ => {}
        }

        if candidates.is_empty() {
            return Err(CoreError::ExecutorUnavailable(format!(
                "no safe implementation is available for {}",
                proposal.action.kind()
            )));
        }

        candidates.sort_by_key(|candidate| candidate.tier);
        Ok(CompiledAction {
            proposal,
            candidates,
        })
    }
}

fn candidate(
    tier: InteractionTier,
    executor: ExecutionDomain,
    operation: impl Into<String>,
) -> ImplementationCandidate {
    ImplementationCandidate {
        tier,
        executor,
        operation: operation.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{ActionCompiler, ExecutorAvailability, InteractionTier};
    use crate::domain::{Action, ActionProposal, ExecutionDomain, ExpectedOutcome, Provenance};
    use uuid::Uuid;

    #[test]
    fn navigation_compiles_only_the_registered_browser_route() {
        let url = "https://example.com/docs";
        let compiled = ActionCompiler
            .compile(
                ActionProposal {
                    id: Uuid::new_v4(),
                    task_id: Uuid::new_v4(),
                    action: Action::NavigateUrl {
                        url: url.into(),
                        new_tab: false,
                    },
                    expected_outcome: ExpectedOutcome::UserAnswered,
                    target_resource: url.into(),
                    provenance: Provenance::user(),
                    metadata: Default::default(),
                },
                &ExecutorAvailability::default(),
            )
            .expect("registered browser navigation route");

        assert_eq!(compiled.candidates.len(), 1);
        assert_eq!(
            compiled.candidates[0].tier,
            InteractionTier::StructuredIntegration
        );
        assert_eq!(compiled.candidates[0].executor, ExecutionDomain::Browser);
        assert_eq!(compiled.candidates[0].operation, "browser integration");
    }

    #[test]
    fn navigation_is_unavailable_without_the_browser_adapter() {
        let availability = ExecutorAvailability {
            browser_dom: false,
            ..ExecutorAvailability::default()
        };
        let error = ActionCompiler
            .compile(
                ActionProposal {
                    id: Uuid::new_v4(),
                    task_id: Uuid::new_v4(),
                    action: Action::NavigateUrl {
                        url: "https://example.com".into(),
                        new_tab: false,
                    },
                    expected_outcome: ExpectedOutcome::UserAnswered,
                    target_resource: "https://example.com".into(),
                    provenance: Provenance::user(),
                    metadata: Default::default(),
                },
                &availability,
            )
            .expect_err("browser navigation requires a connected browser adapter");
        assert!(error.to_string().contains("no safe implementation"));
    }

    #[test]
    fn native_text_entry_requires_the_negotiated_accessibility_executor() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let proposal = || ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            action: Action::TypeText {
                application: "com.example.Editor".into(),
                selector: None,
                text: "Hello".into(),
                sensitive: false,
            },
            expected_outcome: ExpectedOutcome::UserAnswered,
            target_resource: "com.example.Editor".into(),
            provenance: Provenance::user(),
            metadata: Default::default(),
        };
        let unavailable = ActionCompiler
            .compile(proposal(), &ExecutorAvailability::default())
            .expect_err("the native text-entry feature was not negotiated");
        assert!(
            unavailable
                .to_string()
                .contains("focused text-entry support")
        );

        let compiled = ActionCompiler
            .compile(
                proposal(),
                &ExecutorAvailability {
                    native_text_entry: true,
                    ..ExecutorAvailability::default()
                },
            )
            .expect("negotiated native text-entry route");
        assert_eq!(compiled.candidates.len(), 1);
        assert_eq!(compiled.candidates[0].tier, InteractionTier::Accessibility);
        assert_eq!(compiled.candidates[0].executor, ExecutionDomain::Native);
    }
}
