//! User-selected interaction style. Modes affect planning behavior, never
//! grant capabilities or bypass the broker's ordinary permission checks.

use crate::domain::Action;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InteractionMode {
    Guide,
    #[default]
    Assist,
    Autonomous,
}

impl InteractionMode {
    pub const SETTING_KEY: &'static str = "interaction.mode";

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "guide" => Some(Self::Guide),
            "assist" => Some(Self::Assist),
            "autonomous" => Some(Self::Autonomous),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Guide => "guide",
            Self::Assist => "assist",
            Self::Autonomous => "autonomous",
        }
    }

    /// Guide mode is a capability restriction enforced both during tool
    /// discovery and again immediately before action compilation/dispatch.
    pub fn permits_action(self, action: &Action) -> bool {
        match self {
            Self::Guide => matches!(
                action,
                Action::InspectModelConnections {}
                    | Action::SearchMemories { .. }
                    | Action::InspectDevicePreferences {}
                    | Action::SearchConversations { .. }
                    | Action::FetchPublic { .. }
                    | Action::ResearchPublic { .. }
                    | Action::InspectApplication { .. }
                    | Action::FindApplicationCapabilities { .. }
                    | Action::InspectFileActivity { .. }
                    | Action::InspectStoredData {}
                    | Action::InspectBrowserPage {}
                    | Action::InspectBrowserForm {}
                    | Action::WatchBrowserDownload { .. }
                    | Action::WatchEditor { .. }
                    | Action::ReadFile { .. }
                    | Action::ReadImageText { .. }
                    | Action::ReadDocuments { .. }
                    | Action::ListDirectory { .. }
                    | Action::SearchFiles { .. }
                    | Action::CompareFiles { .. }
                    | Action::AskUser { .. }
            ) || matches!(action, Action::OrganizeFolder { organization } if organization.preview),
            Self::Assist | Self::Autonomous => true,
        }
    }

    pub fn permits_tool(self, name: &str) -> bool {
        match self {
            Self::Guide => matches!(
                name,
                "inspect_model_connections"
                    | "search_memories"
                    | "inspect_device_preferences"
                    | "search_conversations"
                    | "fetch_public"
                    | crate::public_research::TOOL
                    | "inspect_application"
                    | crate::application_capabilities::TOOL
                    | crate::file_activity::TOOL
                    | crate::stored_data::TOOL
                    | "inspect_browser_page"
                    | crate::browser_form::INSPECT
                    | "watch_browser_download"
                    | crate::editor_watch::TOOL
                    | "read_file"
                    | "read_image_text"
                    | "read_documents"
                    | "organize_folder"
                    | "list_directory"
                    | "search_files"
                    | "compare_files"
                    | "ask_user"
            ),
            Self::Assist | Self::Autonomous => true,
        }
    }

    pub const fn planner_instruction(self) -> &'static str {
        match self {
            Self::Guide => {
                "Interaction mode is Guide: explain and inspect only. The available tool list is read-only; do not attempt to mutate files, applications, browser state, or devices."
            }
            Self::Assist => {
                "Interaction mode is Assist: carry out the user's requested steps, while every existing permission, approval, scope, and verification rule remains in force."
            }
            Self::Autonomous => {
                "Interaction mode is Autonomous: continue the explicitly delegated goal through compatible steps, while every existing permission, approval, scope, and verification rule remains in force. This mode grants no additional authority."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::InteractionMode;
    use crate::domain::Action;

    #[test]
    fn guide_mode_is_read_only_and_other_modes_do_not_change_authority() {
        let read = Action::ReadFile {
            path: "report.txt".into(),
            max_bytes: 128,
        };
        let write = Action::WriteFile {
            path: "report.txt".into(),
            content: "updated".into(),
            overwrite: true,
        };

        assert!(InteractionMode::Guide.permits_action(&read));
        assert!(!InteractionMode::Guide.permits_action(&write));
        assert!(InteractionMode::Assist.permits_action(&write));
        assert!(InteractionMode::Autonomous.permits_action(&write));
        assert!(InteractionMode::Guide.permits_tool("ask_user"));
        assert!(!InteractionMode::Guide.permits_tool("write_file"));
        assert!(InteractionMode::parse("AUTONOMOUS") == Some(InteractionMode::Autonomous));
        assert!(InteractionMode::parse("administrator").is_none());
        assert!(
            InteractionMode::Autonomous
                .planner_instruction()
                .contains("grants no additional authority")
        );
    }
}
