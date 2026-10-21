use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Provenance;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionDomain {
    Native,
    Browser,
    Sandbox,
    Privileged,
    UserInteraction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserScrollDirection {
    Up,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserTabOperation {
    ZoomIn,
    ResetZoom,
    Mute,
    Unmute,
    EnterFullscreen,
    ExitFullscreen,
    ScrollToTop,
    Reload,
    GoBack,
    GoForward,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserTabState {
    Zoom { factor: f64, default_factor: f64 },
    Muted { muted: bool },
    Fullscreen { fullscreen: bool },
    ScrollPosition { scroll_x: f64, scroll_y: f64 },
    Navigation { navigation_generation: u64 },
}

impl BrowserTabOperation {
    pub fn expected_state(self, before: &BrowserTabState) -> Option<BrowserTabState> {
        match (self, before) {
            (
                Self::ZoomIn,
                BrowserTabState::Zoom {
                    factor,
                    default_factor,
                },
            ) if factor.is_finite()
                && (0.25..5.0).contains(factor)
                && default_factor.is_finite()
                && (0.25..=5.0).contains(default_factor) =>
            {
                let next = [
                    0.25,
                    1.0 / 3.0,
                    0.5,
                    2.0 / 3.0,
                    0.75,
                    0.8,
                    0.9,
                    1.0,
                    1.1,
                    1.25,
                    1.5,
                    1.75,
                    2.0,
                    2.5,
                    3.0,
                    4.0,
                    5.0,
                ]
                .into_iter()
                .find(|candidate| *candidate > *factor + 0.005)?;
                Some(BrowserTabState::Zoom {
                    factor: (next * 1000.0).round() / 1000.0,
                    default_factor: *default_factor,
                })
            }
            (
                Self::ResetZoom,
                BrowserTabState::Zoom {
                    factor,
                    default_factor,
                },
            ) if factor.is_finite()
                && (0.25..=5.0).contains(factor)
                && default_factor.is_finite()
                && (0.25..=5.0).contains(default_factor) =>
            {
                Some(BrowserTabState::Zoom {
                    factor: *default_factor,
                    default_factor: *default_factor,
                })
            }
            (Self::Mute, BrowserTabState::Muted { .. }) => {
                Some(BrowserTabState::Muted { muted: true })
            }
            (Self::Unmute, BrowserTabState::Muted { .. }) => {
                Some(BrowserTabState::Muted { muted: false })
            }
            (Self::EnterFullscreen, BrowserTabState::Fullscreen { .. }) => {
                Some(BrowserTabState::Fullscreen { fullscreen: true })
            }
            (Self::ExitFullscreen, BrowserTabState::Fullscreen { fullscreen: true }) => {
                Some(BrowserTabState::Fullscreen { fullscreen: false })
            }
            (Self::ScrollToTop, BrowserTabState::ScrollPosition { scroll_x, scroll_y })
                if scroll_x.is_finite()
                    && scroll_y.is_finite()
                    && scroll_x.abs() <= 10_000_000.0
                    && (0.0..=10_000_000.0).contains(scroll_y) =>
            {
                Some(BrowserTabState::ScrollPosition {
                    scroll_x: *scroll_x,
                    scroll_y: 0.0,
                })
            }
            (
                Self::Reload | Self::GoBack | Self::GoForward,
                BrowserTabState::Navigation {
                    navigation_generation,
                },
            ) if *navigation_generation > 0 && *navigation_generation < 9_007_199_254_740_991 => {
                Some(BrowserTabState::Navigation {
                    navigation_generation: navigation_generation + 1,
                })
            }
            _ => None,
        }
    }

    pub fn is_navigation(self) -> bool {
        matches!(self, Self::Reload | Self::GoBack | Self::GoForward)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ZoomIn => "increase the active tab zoom to the next browser level",
            Self::ResetZoom => "reset the active tab zoom to Chrome's default",
            Self::Mute => "mute the active tab",
            Self::Unmute => "unmute the active tab",
            Self::EnterFullscreen => "make the active Chrome window fullscreen",
            Self::ExitFullscreen => "exit fullscreen for the active Chrome window",
            Self::ScrollToTop => "scroll the active paired page to the top",
            Self::Reload => "reload the active paired browser tab",
            Self::GoBack => "navigate the active paired browser tab back one page",
            Self::GoForward => "navigate the active paired browser tab forward one page",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserFolder {
    Desktop,
    Documents,
    Downloads,
    Movies,
    Music,
    Pictures,
    Public,
    Trash,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementSelector {
    pub role: Option<String>,
    pub label: Option<String>,
    pub automation_id: Option<String>,
    pub browser_selector: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Condition {
    FileExists {
        path: PathBuf,
    },
    FolderExists {
        path: PathBuf,
    },
    FileAbsent {
        path: PathBuf,
    },
    ApplicationRunning {
        application: String,
    },
    UrlEquals {
        url: String,
    },
    ElementPresent {
        selector: ElementSelector,
    },
    BrowserControlValue {
        target: crate::browser_target::BrowserTarget,
        selector: ElementSelector,
        value: bool,
    },
    BrowserFieldValue {
        target: crate::browser_target::BrowserTarget,
        selector: ElementSelector,
        value_sha256: String,
    },
    BrowserSelectValue {
        target: crate::browser_target::BrowserTarget,
        selector: ElementSelector,
        option_sha256: String,
    },
    BrowserElementVisibility {
        target: crate::browser_target::BrowserTarget,
        selector: ElementSelector,
        visible: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExpectedOutcome {
    BrowserInspected {
        target: crate::browser_target::BrowserTarget,
    },
    DirectoryPage {
        path: PathBuf,
        page_size: u32,
        cursor: Option<String>,
    },
    SignedApplication {
        target: crate::application_target::ApplicationTarget,
    },
    OpenedBrowserTab {
        target: crate::application_target::ApplicationTarget,
        url: String,
        #[serde(default)]
        new_window: bool,
    },
    BrowserUrlDispatched {
        target: crate::application_target::ApplicationTarget,
        url: String,
    },
    ApplicationControlValue {
        target: crate::application_target::ApplicationTarget,
        control_id: String,
        value: ApplicationControlValue,
    },
    ApplicationToggleValue {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
        binding_id: String,
        control_id: String,
        selector: ElementSelector,
        value: bool,
    },
    ApplicationTextValue {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
        control_id: String,
        value_sha256: String,
        selection_location: u64,
        selection_length: u64,
    },
    ApplicationElementVisibility {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
        binding_id: String,
        selector: ElementSelector,
        visible: bool,
    },
    PublicResource {
        url: String,
    },
    BrowserScrolled {
        target: crate::browser_target::BrowserTarget,
        start_y: f64,
        direction: BrowserScrollDirection,
        pixels: u16,
    },
    BrowserTabControlled {
        target: crate::browser_target::BrowserTarget,
        operation: BrowserTabOperation,
        before: BrowserTabState,
        after: BrowserTabState,
    },
    Condition {
        condition: Condition,
    },
    FileContains {
        path: PathBuf,
        sha256: String,
    },
    FilesCompared {
        first: PathBuf,
        second: PathBuf,
        first_sha256: String,
        second_sha256: String,
        first_parent_identity: String,
        second_parent_identity: String,
    },
    FilesSearched {
        root: PathBuf,
        root_identity: crate::contracts::FileIdentity,
        query_sha256: String,
        max_results: u32,
    },
    FileMoved {
        source: PathBuf,
        destination: PathBuf,
        identity: crate::contracts::FileIdentity,
        source_parent_identity: String,
        destination_parent_identity: String,
        sha256: String,
    },
    FileMatchesStream {
        path: PathBuf,
        channel_id: String,
        producer_node: String,
        maximum_bytes: u64,
    },
    FileReadMatchesStream {
        path: PathBuf,
        channel_id: String,
        producer_node: String,
        output_port: String,
        consumer_node: String,
        maximum_bytes: u64,
    },
    CommandExit {
        code: i32,
    },
    ExternalSuccess {
        marker: String,
    },
    UserAnswered,
}

/// The only value types exposed by Sage's first-party learned application
/// control primitive. These values remain data; the native adapter never
/// interprets them as code or selectors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ApplicationControlValue {
    Boolean(bool),
    Number(f64),
}

impl ApplicationControlValue {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Boolean(_) => Ok(()),
            Self::Number(value) if value.is_finite() => Ok(()),
            Self::Number(_) => Err("Application control value must be finite".into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    FetchPublic {
        url: String,
        max_bytes: u64,
    },
    OpenApplication {
        application: String,
    },
    OpenUserFolder {
        application: String,
        folder: UserFolder,
    },
    InspectApplication {
        application: String,
    },
    OpenBrowserTab {
        application: String,
        url: String,
        #[serde(default)]
        new_window: bool,
    },
    SetApplicationControl {
        application: String,
        system_id: Uuid,
        system_fingerprint: String,
        capability_id: String,
        control_id: String,
        value: ApplicationControlValue,
    },
    ActivateApplicationControl {
        application: String,
        selector: ElementSelector,
        expected_selector: ElementSelector,
        expected_visible: bool,
    },
    SetApplicationToggle {
        application: String,
        selector: ElementSelector,
        value: bool,
    },
    SetBrowserControl {
        selector: ElementSelector,
        value: bool,
    },
    FillBrowserField {
        selector: ElementSelector,
        text: String,
    },
    InspectBrowserPage {},
    SearchBrowserPage {
        selector: ElementSelector,
        query: String,
    },
    SelectBrowserOption {
        selector: ElementSelector,
        option_label: String,
    },
    FollowBrowserLink {
        selector: ElementSelector,
    },
    ActivateBrowserControl {
        selector: ElementSelector,
        expected_selector: ElementSelector,
        expected_visible: bool,
    },
    ScrollBrowserPage {
        direction: BrowserScrollDirection,
        pixels: u16,
    },
    BrowserTabControl {
        operation: BrowserTabOperation,
    },
    CloseApplication {
        application: String,
    },
    ReadFile {
        path: PathBuf,
        max_bytes: u64,
    },
    ListDirectory {
        path: PathBuf,
        page_size: u32,
        cursor: Option<String>,
    },
    SearchFiles {
        root: PathBuf,
        query: String,
        max_results: u32,
    },
    WriteFile {
        path: PathBuf,
        content: String,
        overwrite: bool,
    },
    CopyFile {
        source: PathBuf,
        destination: PathBuf,
    },
    CompareFiles {
        first: PathBuf,
        second: PathBuf,
    },
    MoveFile {
        source: PathBuf,
        destination: PathBuf,
    },
    DeleteFile {
        path: PathBuf,
    },
    CreateFolder {
        path: PathBuf,
    },
    ClickElement {
        application: String,
        selector: ElementSelector,
    },
    TypeText {
        application: String,
        selector: Option<ElementSelector>,
        text: String,
        sensitive: bool,
    },
    PressShortcut {
        application: String,
        keys: Vec<String>,
    },
    NavigateUrl {
        url: String,
        new_tab: bool,
    },
    DownloadFile {
        url: String,
        destination: PathBuf,
    },
    UploadFile {
        path: PathBuf,
        destination_origin: String,
    },
    SendMessage {
        application: String,
        recipient: String,
        content: String,
    },
    SubmitForm {
        origin: String,
        form_id: String,
    },
    RunCommand {
        program: String,
        args: Vec<String>,
        working_directory: Option<PathBuf>,
        network: bool,
        timeout_seconds: u32,
    },
    InstallApplication {
        source: String,
    },
    ChangeSetting {
        namespace: String,
        key: String,
        value: serde_json::Value,
    },
    WaitForCondition {
        condition: Condition,
        timeout_ms: u64,
    },
    AskUser {
        question: String,
    },
}

impl Action {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::FetchPublic { .. } => "fetch_public",
            Self::OpenApplication { .. } => "open_application",
            Self::OpenUserFolder { .. } => "open_user_folder",
            Self::InspectApplication { .. } => "inspect_application",
            Self::OpenBrowserTab { .. } => "open_browser_tab",
            Self::SetApplicationControl { .. } => "set_application_control",
            Self::ActivateApplicationControl { .. } => "activate_application_control",
            Self::SetApplicationToggle { .. } => "set_application_toggle",
            Self::SetBrowserControl { .. } => "set_browser_control",
            Self::FillBrowserField { .. } => "fill_browser_field",
            Self::InspectBrowserPage {} => "inspect_browser_page",
            Self::SearchBrowserPage { .. } => "search_browser_page",
            Self::SelectBrowserOption { .. } => "select_browser_option",
            Self::FollowBrowserLink { .. } => "follow_browser_link",
            Self::ActivateBrowserControl { .. } => "activate_browser_control",
            Self::ScrollBrowserPage { .. } => "scroll_browser_page",
            Self::BrowserTabControl { .. } => "browser_tab_control",
            Self::CloseApplication { .. } => "close_application",
            Self::ReadFile { .. } => "read_file",
            Self::ListDirectory { .. } => "list_directory",
            Self::SearchFiles { .. } => "search_files",
            Self::WriteFile { .. } => "write_file",
            Self::CopyFile { .. } => "copy_file",
            Self::CompareFiles { .. } => "compare_files",
            Self::MoveFile { .. } => "move_file",
            Self::DeleteFile { .. } => "delete_file",
            Self::CreateFolder { .. } => "create_folder",
            Self::ClickElement { .. } => "click_element",
            Self::TypeText { .. } => "type_text",
            Self::PressShortcut { .. } => "press_shortcut",
            Self::NavigateUrl { .. } => "navigate_url",
            Self::DownloadFile { .. } => "download_file",
            Self::UploadFile { .. } => "upload_file",
            Self::SendMessage { .. } => "send_message",
            Self::SubmitForm { .. } => "submit_form",
            Self::RunCommand { .. } => "run_command",
            Self::InstallApplication { .. } => "install_application",
            Self::ChangeSetting { .. } => "change_setting",
            Self::WaitForCondition { .. } => "wait_for_condition",
            Self::AskUser { .. } => "ask_user",
        }
    }

    pub fn domain(&self) -> ExecutionDomain {
        match self {
            Self::ClickElement { application, .. } | Self::TypeText { application, .. }
                if application.starts_with("browser:") =>
            {
                ExecutionDomain::Browser
            }
            Self::NavigateUrl { .. }
            | Self::OpenBrowserTab { .. }
            | Self::InspectBrowserPage {}
            | Self::SearchBrowserPage { .. }
            | Self::SetBrowserControl { .. }
            | Self::FillBrowserField { .. }
            | Self::SelectBrowserOption { .. }
            | Self::FollowBrowserLink { .. }
            | Self::ActivateBrowserControl { .. }
            | Self::ScrollBrowserPage { .. }
            | Self::BrowserTabControl { .. }
            | Self::DownloadFile { .. }
            | Self::UploadFile { .. }
            | Self::SubmitForm { .. } => ExecutionDomain::Browser,
            Self::RunCommand { .. } => ExecutionDomain::Sandbox,
            Self::InstallApplication { .. } => ExecutionDomain::Privileged,
            Self::SetApplicationControl { .. } => ExecutionDomain::Native,
            Self::AskUser { .. } => ExecutionDomain::UserInteraction,
            _ => ExecutionDomain::Native,
        }
    }

    pub fn reversible_hint(&self) -> bool {
        matches!(
            self,
            Self::WriteFile { .. }
                | Self::CopyFile { .. }
                | Self::MoveFile { .. }
                | Self::DeleteFile { .. }
                | Self::CreateFolder { .. }
                | Self::ChangeSetting { .. }
        )
    }

    pub fn redacted_summary(&self) -> String {
        match self {
            Self::OpenUserFolder { folder, .. } => {
                format!("Open the {folder:?} folder in Finder")
            }
            Self::OpenBrowserTab {
                application,
                url,
                new_window,
            } => {
                let placement = if *new_window { "window" } else { "tab" };
                format!("Open {url} in a new {placement} in {application}")
            }
            Self::TypeText {
                application,
                sensitive,
                ..
            } => {
                format!("type text in {application} (sensitive={sensitive})")
            }
            Self::SendMessage {
                application,
                recipient,
                ..
            } => {
                format!("send message with {application} to {recipient}")
            }
            Self::WriteFile {
                path,
                content,
                overwrite,
            } => format!(
                "write {} bytes to {} (overwrite={overwrite})",
                content.len(),
                path.display()
            ),
            Self::RunCommand { program, args, .. } => {
                format!(
                    "run sandboxed program {program} with {} arguments",
                    args.len()
                )
            }
            Self::SetApplicationControl {
                application,
                control_id,
                value,
                ..
            } => format!(
                "set learned control {} in {} to {}",
                control_id.chars().take(12).collect::<String>(),
                application,
                serde_json::to_string(value).unwrap_or_else(|_| "[invalid]".into())
            ),
            Self::ActivateApplicationControl {
                application,
                selector,
                expected_selector,
                expected_visible,
            } => format!(
                "Activate {} labeled {} in {}; verify {} labeled {} becomes {} (application handlers may cause external effects)",
                selector.role.as_deref().unwrap_or("control"),
                selector.label.as_deref().unwrap_or("unlabeled"),
                application,
                expected_selector.role.as_deref().unwrap_or("element"),
                expected_selector.label.as_deref().unwrap_or("unlabeled"),
                if *expected_visible {
                    "visible"
                } else {
                    "hidden"
                }
            ),
            Self::SetApplicationToggle {
                application,
                selector,
                value,
            } => format!(
                "Set {} in {} to {} (application handlers may cause external effects)",
                selector.label.as_deref().unwrap_or("toggle"),
                application,
                if *value { "on" } else { "off" }
            ),
            Self::SetBrowserControl { selector, value } => format!(
                "set browser control {} on the paired browser to {value} (page handlers may run)",
                selector.label.as_deref().unwrap_or("unlabeled control")
            ),
            Self::FillBrowserField { selector, text } => format!(
                "fill browser field {} on the paired browser with {} characters (page handlers may run)",
                selector.label.as_deref().unwrap_or("unlabeled field"),
                text.chars().count()
            ),
            Self::SelectBrowserOption {
                selector,
                option_label,
            } => format!(
                "select an approved {} character option in browser field {} (page handlers may run)",
                option_label.chars().count(),
                selector.label.as_deref().unwrap_or("unlabeled field")
            ),
            Self::FollowBrowserLink { selector } => format!(
                "follow exact same-origin browser link {} (page handlers may cause site effects)",
                selector.label.as_deref().unwrap_or("unlabeled link")
            ),
            Self::ActivateBrowserControl {
                selector,
                expected_selector,
                expected_visible,
            } => format!(
                "Activate the browser {} labeled {}; verify {} labeled {} becomes {}",
                selector.role.as_deref().unwrap_or("control"),
                selector.label.as_deref().unwrap_or("unlabeled"),
                expected_selector.role.as_deref().unwrap_or("element"),
                expected_selector.label.as_deref().unwrap_or("unlabeled"),
                if *expected_visible {
                    "visible"
                } else {
                    "hidden"
                },
            ),
            Self::ScrollBrowserPage { direction, pixels } => {
                format!("scroll the active paired browser page {direction:?} by {pixels} pixels")
            }
            Self::BrowserTabControl { operation } => operation.label().into(),
            _ => self.kind().replace('_', " "),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionProposal {
    pub id: Uuid,
    pub task_id: Uuid,
    pub action: Action,
    pub expected_outcome: ExpectedOutcome,
    pub target_resource: String,
    pub provenance: Provenance,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionNode {
    pub proposal: ActionProposal,
    #[serde(default)]
    pub depends_on: BTreeSet<Uuid>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActionGraph {
    pub goal: String,
    pub nodes: Vec<ActionNode>,
}

impl ActionGraph {
    pub fn validate(&self, task_id: Uuid) -> Result<(), String> {
        if self.goal.trim().is_empty() {
            return Err("plan goal must not be empty".into());
        }
        if self.nodes.is_empty() {
            return Err("plan must contain at least one action".into());
        }
        if self.nodes.len() > 128 {
            return Err("plan exceeds 128 actions".into());
        }

        let ids: BTreeSet<_> = self.nodes.iter().map(|node| node.proposal.id).collect();
        if ids.len() != self.nodes.len() {
            return Err("plan contains duplicate action ids".into());
        }

        for node in &self.nodes {
            if node.proposal.task_id != task_id {
                return Err("action belongs to a different task".into());
            }
            if node.depends_on.contains(&node.proposal.id) {
                return Err("action cannot depend on itself".into());
            }
            if !node.depends_on.is_subset(&ids) {
                return Err("action references an unknown dependency".into());
            }
        }
        crate::plan_bindings::validate_graph(self).map_err(|error| error.to_string())?;

        let mut resolved = BTreeSet::new();
        loop {
            let before = resolved.len();
            for node in &self.nodes {
                if node.depends_on.is_subset(&resolved) {
                    resolved.insert(node.proposal.id);
                }
            }
            if resolved.len() == self.nodes.len() {
                return Ok(());
            }
            if resolved.len() == before {
                return Err("plan contains a dependency cycle".into());
            }
        }
    }
}
