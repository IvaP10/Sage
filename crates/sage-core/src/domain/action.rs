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
    CloseTab,
    PreviousTab,
    NextTab,
    BookmarkPage,
    ReopenLastClosedTab,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserTabState {
    Zoom {
        factor: f64,
        default_factor: f64,
    },
    Muted {
        muted: bool,
    },
    Fullscreen {
        fullscreen: bool,
    },
    ScrollPosition {
        scroll_x: f64,
        scroll_y: f64,
    },
    Navigation {
        navigation_generation: u64,
    },
    TabPresence {
        tab_id: i32,
        window_id: i32,
        exists: bool,
    },
    TabSelection {
        source_tab_id: i32,
        destination_tab_id: i32,
        window_id: i32,
    },
    ActiveTab {
        tab_id: i32,
        window_id: i32,
    },
    Bookmark {
        url: String,
        exists: bool,
    },
    RestorableTabSession {
        session_id: String,
    },
    RestoredTabSession {
        session_id: String,
        tab_id: i32,
        window_id: i32,
    },
}

impl BrowserTabOperation {
    pub const ALL: [Self; 15] = [
        Self::ZoomIn,
        Self::ResetZoom,
        Self::Mute,
        Self::Unmute,
        Self::EnterFullscreen,
        Self::ExitFullscreen,
        Self::ScrollToTop,
        Self::Reload,
        Self::GoBack,
        Self::GoForward,
        Self::CloseTab,
        Self::PreviousTab,
        Self::NextTab,
        Self::BookmarkPage,
        Self::ReopenLastClosedTab,
    ];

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
            (
                Self::CloseTab,
                BrowserTabState::TabPresence {
                    tab_id,
                    window_id,
                    exists: true,
                },
            ) if *tab_id >= 0 && *window_id >= 0 => Some(BrowserTabState::TabPresence {
                tab_id: *tab_id,
                window_id: *window_id,
                exists: false,
            }),
            (
                Self::PreviousTab | Self::NextTab,
                BrowserTabState::TabSelection {
                    source_tab_id,
                    destination_tab_id,
                    window_id,
                },
            ) if *source_tab_id >= 0
                && *destination_tab_id >= 0
                && *window_id >= 0
                && source_tab_id != destination_tab_id =>
            {
                Some(BrowserTabState::ActiveTab {
                    tab_id: *destination_tab_id,
                    window_id: *window_id,
                })
            }
            (Self::BookmarkPage, BrowserTabState::Bookmark { url, exists: _ })
                if !url.is_empty() && url.len() <= 8192 && !url.chars().any(char::is_control) =>
            {
                Some(BrowserTabState::Bookmark {
                    url: url.clone(),
                    exists: true,
                })
            }
            (Self::ReopenLastClosedTab, BrowserTabState::RestorableTabSession { session_id })
                if !session_id.is_empty() && session_id.len() <= 128 =>
            {
                Some(BrowserTabState::RestoredTabSession {
                    session_id: session_id.clone(),
                    tab_id: -1,
                    window_id: -1,
                })
            }
            _ => None,
        }
    }

    pub fn is_navigation(self) -> bool {
        matches!(self, Self::Reload | Self::GoBack | Self::GoForward)
    }

    pub fn is_tab_metadata_change(self) -> bool {
        self.is_navigation()
            || matches!(
                self,
                Self::CloseTab | Self::PreviousTab | Self::NextTab | Self::ReopenLastClosedTab
            )
    }

    pub fn is_tab_switch(self) -> bool {
        matches!(self, Self::PreviousTab | Self::NextTab)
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
            Self::CloseTab => "close the active paired browser tab",
            Self::PreviousTab => "activate the previous tab in the current Chrome window",
            Self::NextTab => "activate the next tab in the current Chrome window",
            Self::BookmarkPage => "bookmark the active paired browser page",
            Self::ReopenLastClosedTab => "reopen the most recently closed Chrome tab",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserFolder {
    Applications,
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
    MemorySearch { request_digest: String },
    MemoryStored { id: Uuid, record_digest: String },
    MemoryForgotten { id: Uuid },
    DevicePreferencesRead,
    DevicePreferencesChanged { state: crate::companion_devices::DeviceDirectory },
    CompanionItemStored { review: crate::companion_devices::CompanionShareReview },
    AirDropReported { action_id: Uuid, review_digest: String },
    ScheduleCreated { definition: Box<crate::schedule_control::PreparedSchedule> },
    ModelSettingsRead,
    ModelSettingsSelected {
        state: crate::model_control::ModelSettings,
    },
    ConversationSearch {
        request_digest: String,
    },
    ConversationOpened { anchor: crate::conversation_navigation::ViewAnchor },
    ConversationUpdated {
        state: crate::conversation_control::ConversationState,
    },
    ApplicationCapabilities { request_digest: String },
    WorkSessionCaptured { snapshot_sha256: String },
    FileActivityRead { query_sha256: String },
    StoredDataInspected,
    SageFeatureDisabled { feature: crate::sage_preferences::Feature },
    ApplicationWindowChanged {
        target: crate::application_target::ApplicationTarget,
        anchor: crate::application_window::WindowAnchor,
    },
    AudioOutputChanged {
        anchor: crate::system_audio::AudioAnchor,
    },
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
    OpenedUserFolder {
        target: crate::application_target::ApplicationTarget,
        folder: UserFolder,
    },
    OpenedLocalItem {
        review_digest: String,
        path_sha256: String,
    },
    DocumentImageInserted { review_digest: String, document_id_sha256: String, process_id: u32, image_count: u32 },
    BrowserDownloadCompleted { review_digest: String },
    BrowserFormInspected { target: crate::browser_target::BrowserTarget },
    BrowserFormFilled { target: crate::browser_target::BrowserTarget, snapshot_id: Uuid, field_count: u32 },
    PdfMatchShown { review_digest: String },
    ImagePdfCreated { review_digest: String, page_count: u32 },
    PdfMerged { review_digest: String, source_count: u32 },
    PdfTablesExported { review_digest: String },
    DocumentReviewPublished { review_digest: String, source_count: u32 },
    EditorWatchCompleted { review_digest: String },
    EditorLineWrap { target: crate::application_target::ApplicationTarget, anchor: Box<crate::editor_line_wrap::Anchor> },
    FolderOrganization { review_digest: String },
    ClosedApplication {
        target: crate::application_target::ApplicationTarget,
        anchor: crate::application_target::ApplicationCloseAnchor,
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
    ApplicationEdited {
        target: crate::application_target::ApplicationTarget,
        anchor: Box<crate::application_edit::EditingAnchor>,
    },
    PublicResource {
        url: String,
    },
    PublicResearch {
        request_sha256: String,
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
    BrowserTextFound {
        target: crate::browser_target::BrowserTarget,
        query_sha256: String,
    },
    Condition {
        condition: Condition,
    },
    FileContains {
        path: PathBuf,
        sha256: String,
    },
    DocumentRead {
        path: PathBuf,
        identity: crate::contracts::FileIdentity,
        maximum_bytes: u64,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalFileSelection {
    FinderSelection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum LocalFileInputs {
    Paths(Vec<PathBuf>),
    Selection { source: LocalFileSelection },
}

impl LocalFileInputs {
    pub fn paths(&self) -> Option<&[PathBuf]> {
        match self {
            Self::Paths(paths) => Some(paths),
            Self::Selection { .. } => None,
        }
    }
}

impl From<Vec<PathBuf>> for LocalFileInputs {
    fn from(paths: Vec<PathBuf>) -> Self {
        Self::Paths(paths)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    SearchMemories { query: String, enabled_only: bool, max_results: u32, cursor: Option<String> },
    RememberMemory { kind: crate::knowledge::MemoryKind, subject: String, content: String, scope: crate::memory_control::MemoryScope },
    UpdateMemory { id: Uuid, expected_digest: String, subject: String, content: String },
    ForgetMemory { id: Uuid, expected_digest: String },
    InspectDevicePreferences {},
    SaveDevicePreference {
        expected_revision: u64,
        expected_digest: String,
        device: crate::companion_devices::DeviceProfileInput,
    },
    ForgetDevicePreference {
        id: Uuid,
        expected_revision: u64,
        expected_digest: String,
    },
    ShareWithCompanion {
        recipient: crate::companion_devices::CompanionRecipient,
        content: crate::companion_devices::CompanionContent,
    },
    ShareWithDevice {
        method: crate::companion_devices::ShareMethod,
        recipient: Option<crate::companion_devices::CompanionRecipient>,
        content: crate::companion_devices::CompanionContent,
    },
    CreateSchedule { schedule: crate::schedule_control::ScheduleRequest },
    InspectModelConnections {},
    SelectModelConnection {
        selection: crate::model_configuration::Selection,
        expected_revision: u64,
        expected_digest: String,
    },
    SearchConversations {
        query: String,
        #[serde(default)]
        include_messages: bool,
        archived: Option<bool>,
        max_results: u32,
        cursor: Option<String>,
    },
    OpenConversation { id: Uuid, expected_digest: String },
    UpdateConversation {
        id: Uuid,
        expected_digest: String,
        title: Option<String>,
        pinned: Option<bool>,
        archived: Option<bool>,
    },
    FetchPublic {
        url: String,
        max_bytes: u64,
    },
    ResearchPublic {
        query: String,
        sources: Vec<String>,
    },
    OpenApplication {
        application: String,
    },
    OpenUserFolder {
        application: String,
        folder: UserFolder,
    },
    OpenLocalItem {
        path: PathBuf,
        #[serde(default)]
        application: Option<String>,
    },
    InsertDocumentImage {
        application: String,
    },
    SetEditorLineWrap {
        application: String,
        enabled: bool,
    },
    ShowPdfMatch {
        path: Option<PathBuf>,
        query: String,
        occurrence: u32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        semantic: bool,
    },
    ComposeImagePdf {
        images: LocalFileInputs,
        destination: PathBuf,
    },
    MergePdfDocuments {
        documents: Vec<PathBuf>,
        destination: PathBuf,
    },
    ExportPdfTables {
        source: Option<PathBuf>,
        destination: Option<PathBuf>,
    },
    ReviewDocumentCollection { review: crate::document_review::Request },
    WatchEditor {
        #[serde(default = "crate::editor_watch::default_seconds")]
        seconds: u32,
        #[serde(default)]
        focus: Option<String>,
    },
    InspectApplication {
        application: String,
    },
    FindApplicationCapabilities {
        operations: Vec<String>,
        subjects: Vec<String>,
        application: Option<String>,
    },
    ControlApplicationWindow {
        application: Option<String>,
        operation: crate::application_window::WindowOperation,
        window_title: Option<String>,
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
    InspectBrowserForm {},
    FillBrowserForm {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_id: Option<Uuid>,
        answers: Vec<crate::browser_form::Answer>,
    },
    SearchBrowserPage {
        selector: ElementSelector,
        query: String,
    },
    FindBrowserText {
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
    ReadImageText { path: PathBuf },
    ReadDocuments {
        sources: LocalFileInputs,
    },
    RestoreWorkSession {
        session: crate::session_restore::SessionRequest,
    },
    SaveWorkSession {
        capture: crate::workspace_capture::Request,
    },
    InspectFileActivity {
        activity: crate::file_activity::Query,
    },
    InspectStoredData {},
    DisableSageFeature { feature: crate::sage_preferences::Feature },
    OrganizeFolder {
        organization: crate::folder_organization::Request,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filter: Option<crate::execution::search::FileSearchFilter>,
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
    EditApplication {
        application: Option<String>,
        operation: crate::application_edit::EditingOperation,
    },
    NavigateUrl {
        url: String,
        new_tab: bool,
    },
    DownloadFile {
        url: String,
        destination: PathBuf,
    },
    WatchBrowserDownload {
        selector: crate::browser_download::Selector,
        wait_seconds: u32,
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
    pub(crate) fn sharing_request(&self) -> Option<(
        crate::companion_devices::ShareMethod,
        Option<&crate::companion_devices::CompanionRecipient>,
        &crate::companion_devices::CompanionContent,
    )> {
        use crate::companion_devices::ShareMethod;
        match self {
            Self::ShareWithCompanion { recipient, content } => Some((ShareMethod::Companion, Some(recipient), content)),
            Self::ShareWithDevice { method, recipient, content } => Some((*method, recipient.as_ref(), content)),
            _ => None,
        }
    }

    pub(crate) fn sharing_content_mut(&mut self) -> Option<&mut crate::companion_devices::CompanionContent> {
        match self {
            Self::ShareWithCompanion { content, .. } | Self::ShareWithDevice { content, .. } => Some(content),
            _ => None,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::SearchMemories { .. } => "search_memories",
            Self::RememberMemory { .. } => "remember_memory",
            Self::UpdateMemory { .. } => "update_memory",
            Self::ForgetMemory { .. } => "forget_memory",
            Self::InspectDevicePreferences {} => "inspect_device_preferences",
            Self::ShareWithCompanion { .. } => "share_with_companion",
            Self::ShareWithDevice { .. } => "share_with_device",
            Self::SaveDevicePreference { .. } => "save_device_preference",
            Self::ForgetDevicePreference { .. } => "forget_device_preference",
            Self::CreateSchedule { .. } => "create_schedule",
            Self::InspectModelConnections {} => "inspect_model_connections",
            Self::SelectModelConnection { .. } => "select_model_connection",
            Self::SearchConversations { .. } => "search_conversations",
            Self::OpenConversation { .. } => "open_conversation",
            Self::UpdateConversation { .. } => "update_conversation",
            Self::FetchPublic { .. } => "fetch_public",
            Self::ResearchPublic { .. } => crate::public_research::TOOL,
            Self::OpenApplication { .. } => "open_application",
            Self::OpenUserFolder { .. } => "open_user_folder",
            Self::OpenLocalItem { .. } => "open_local_item",
            Self::InsertDocumentImage { .. } => crate::document_image::TOOL,
            Self::SetEditorLineWrap { .. } => crate::editor_line_wrap::TOOL,
            Self::ShowPdfMatch { .. } => "show_pdf_match",
            Self::ComposeImagePdf { .. } => "compose_image_pdf",
            Self::MergePdfDocuments { .. } => crate::pdf_assembly::MERGE_TOOL,
            Self::ExportPdfTables { .. } => "export_pdf_tables",
            Self::ReviewDocumentCollection { .. } => crate::document_review::TOOL,
            Self::WatchEditor { .. } => crate::editor_watch::TOOL,
            Self::InspectApplication { .. } => "inspect_application",
            Self::FindApplicationCapabilities { .. } => crate::application_capabilities::TOOL,
            Self::ControlApplicationWindow { .. } => "control_application_window",
            Self::OpenBrowserTab { .. } => "open_browser_tab",
            Self::SetApplicationControl { .. } => "set_application_control",
            Self::ActivateApplicationControl { .. } => "activate_application_control",
            Self::SetApplicationToggle { .. } => "set_application_toggle",
            Self::SetBrowserControl { .. } => "set_browser_control",
            Self::FillBrowserField { .. } => "fill_browser_field",
            Self::InspectBrowserPage {} => "inspect_browser_page",
            Self::InspectBrowserForm {} => crate::browser_form::INSPECT,
            Self::FillBrowserForm { .. } => crate::browser_form::FILL,
            Self::SearchBrowserPage { .. } => "search_browser_page",
            Self::FindBrowserText { .. } => "find_browser_text",
            Self::SelectBrowserOption { .. } => "select_browser_option",
            Self::FollowBrowserLink { .. } => "follow_browser_link",
            Self::ActivateBrowserControl { .. } => "activate_browser_control",
            Self::ScrollBrowserPage { .. } => "scroll_browser_page",
            Self::BrowserTabControl { .. } => "browser_tab_control",
            Self::CloseApplication { .. } => "close_application",
            Self::ReadFile { .. } => "read_file",
            Self::ReadImageText { .. } => "read_image_text",
            Self::ReadDocuments { .. } => "read_documents",
            Self::RestoreWorkSession { .. } => crate::session_restore::TOOL,
            Self::SaveWorkSession { .. } => crate::workspace_capture::TOOL,
            Self::InspectFileActivity { .. } => crate::file_activity::TOOL,
            Self::InspectStoredData {} => crate::stored_data::TOOL,
            Self::DisableSageFeature { .. } => crate::sage_preferences::TOOL,
            Self::OrganizeFolder { .. } => crate::folder_organization::TOOL,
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
            Self::EditApplication { .. } => "edit_application",
            Self::PressShortcut { .. } => "press_shortcut",
            Self::NavigateUrl { .. } => "navigate_url",
            Self::DownloadFile { .. } => "download_file",
            Self::WatchBrowserDownload { .. } => "watch_browser_download",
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
            | Self::InspectBrowserForm {}
            | Self::FillBrowserForm { .. }
            | Self::SearchBrowserPage { .. }
            | Self::FindBrowserText { .. }
            | Self::SetBrowserControl { .. }
            | Self::FillBrowserField { .. }
            | Self::SelectBrowserOption { .. }
            | Self::FollowBrowserLink { .. }
            | Self::ActivateBrowserControl { .. }
            | Self::ScrollBrowserPage { .. }
            | Self::BrowserTabControl { .. }
            | Self::DownloadFile { .. }
            | Self::WatchBrowserDownload { .. }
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
                | Self::ComposeImagePdf { .. }
                | Self::MergePdfDocuments { .. }
                | Self::ExportPdfTables { .. }
                | Self::ReviewDocumentCollection { .. }
                | Self::ChangeSetting { .. }
        ) || matches!(self, Self::OrganizeFolder { organization } if !organization.preview)
    }

    pub fn redacted_summary(&self) -> String {
        match self {
            Self::ControlApplicationWindow {
                application,
                operation,
                window_title,
            } => format!(
                "{}{} in {}",
                operation.label(),
                window_title
                    .as_ref()
                    .map(|title| format!(" {title}"))
                    .unwrap_or_default(),
                application.as_deref().unwrap_or("the current application")
            ),
            Self::EditApplication {
                application,
                operation,
            } => format!(
                "{} in {}",
                operation.label(),
                application.as_deref().unwrap_or("the current application")
            ),
            Self::OpenUserFolder { folder, .. } => {
                format!("Open the {folder:?} folder in Finder")
            }
            Self::OpenLocalItem { .. } => "Open the reviewed local item".into(),
            Self::InsertDocumentImage { .. } => "Insert the reviewed Finder image".into(),
            Self::SetEditorLineWrap { .. } => "Set the reviewed line-wrapping state".into(),
            Self::ShowPdfMatch { .. } => "Show the matching PDF passage".into(),
            Self::ComposeImagePdf { .. } => "Combine the reviewed images into a PDF".into(),
            Self::MergePdfDocuments { .. } => "Merge the reviewed PDFs in order".into(),
            Self::ExportPdfTables { .. } => "Export PDF tables to a workbook".into(),
            Self::ReviewDocumentCollection { .. } => "Create a cited literature review".into(),
            Self::WatchEditor { .. } => "Review the work in the current editor".into(),
            Self::FindApplicationCapabilities { .. } => "Look up installed app capabilities".into(),
            Self::ReadDocuments { .. } => "Read the selected document set".into(),
            Self::ResearchPublic { .. } => "Research public sources".into(),
            Self::RestoreWorkSession { .. } => "Restore the recorded working session".into(),
            Self::SaveWorkSession { .. } => "Save the current working session".into(),
            Self::InspectFileActivity { .. } => "Read verified file activity".into(),
            Self::InspectStoredData {} => "Read Sage’s stored data inventory".into(),
            Self::DisableSageFeature { feature } => format!("Disable {}", feature.label()),
            Self::ReadImageText { .. } => "Recognize text in the reviewed local image".into(),
            Self::OrganizeFolder { organization } if organization.downloaded_rename.is_some() => {
                if organization.preview { "Preview the download rename".into() } else { "Find and rename a Chrome download".into() }
            },
            Self::OrganizeFolder { organization } => if organization.preview {
                "Preview folder organization".into()
            } else {
                "Organize files in one folder".into()
            },
            Self::WatchBrowserDownload { .. } => "Watch the reviewed Chrome download".into(),
            Self::InspectBrowserForm {} => "Inspect the paired browser form".into(),
            Self::FillBrowserForm { answers, .. } => format!("Enter {} reviewed blank form fields", answers.len()),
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
            Self::FindBrowserText { query } => format!(
                "find {} characters of text on the paired browser page",
                query.chars().count()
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
