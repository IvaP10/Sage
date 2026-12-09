use std::path::Path;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::{ActionProposal, Condition, ExpectedOutcome, Provenance, ProvenanceSource};
use crate::error::{CoreError, CoreResult};
use crate::execution::ExecutionReceipt;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Evidence {
    MemorySearch { request_digest: String, result_digest: String },
    MemoryState { id: uuid::Uuid, digest: Option<String> },
    DevicePreferences { state: crate::companion_devices::DeviceDirectory },
    CompanionStorageReceipt { review: crate::companion_devices::CompanionShareReview, transfer_id: uuid::Uuid },
    AirDropReport { action_id: uuid::Uuid, review_digest: String },
    ScheduleCreated { id:uuid::Uuid,definition_digest:String },
    FolderOrganization { review_digest: String, plan_digest: String },
    ModelSettings { state:crate::model_control::ModelSettings },
    ConversationView { readback: crate::conversation_navigation::ViewReadback },
    ConversationSearch {
        request_digest: String,
        result_digest: String,
    },
    ConversationState {
        state: crate::conversation_control::ConversationState,
    },
    ApplicationCapabilities { request_digest: String, result_digest: String },
    FileActivity { query_sha256: String, page_sha256: String },
    StoredDataInventory { inventory_sha256: String },
    SageFeatureDisabled { feature: crate::sage_preferences::Feature },
    WorkSessionCaptured {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot: Option<crate::workspace_capture::Snapshot>,
    },
    DocumentReviewPublished { review_digest: String, result_digest: String, source_count: u32 },
    ApplicationWindowState {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
        binding_id: uuid::Uuid,
        window_id: String,
        state: crate::application_window::WindowState,
    },
    AudioOutputState {
        binding_id: uuid::Uuid,
        state: crate::system_audio::AudioState,
    },
    ApplicationEdited {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
        binding_id: uuid::Uuid,
        operation: crate::application_edit::EditingOperation,
        state: crate::application_edit::EditingState,
    },
    BrowserInspection {
        target: crate::browser_target::BrowserTarget,
        snapshot_sha256: String,
    },
    BrowserFormInspected {
        target: crate::browser_target::BrowserTarget,
        snapshot_sha256: String,
    },
    BrowserFormFilled {
        target: crate::browser_target::BrowserTarget,
        snapshot_id: uuid::Uuid,
        field_count: u32,
    },
    DirectoryPage {
        path: String,
        page_size: u32,
        cursor: Option<String>,
        page_sha256: String,
        snapshot_sha256: String,
        total_entries: u32,
    },
    SignedApplication {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
    },
    OpenedUserFolder {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
        folder: crate::domain::UserFolder,
        folder_url_sha256: String,
    },
    OpenedLocalItem { review_digest: String, path_sha256: String, process_id: u32 },
    DocumentImageInserted { review_digest: String, document_id_sha256: String, source_sha256: String, process_id: u32, image_count: u32 },
    EditorLineWrap { target: crate::application_target::ApplicationTarget, process_id: u32, readback: crate::editor_line_wrap::Readback },
    BrowserDownloadCompleted {
        review_digest: String,
        stamp_sha256: String,
        bytes: u64,
        finished_at_unix_ms: i64,
    },
    PdfMatchShown {
        review_digest: String,
        view_id: uuid::Uuid,
        page: u32,
        match_sha256: String,
    },
    ImagePdfCreated {
        review_digest: String,
        sha256: String,
        stamp_sha256: String,
        bytes: u64,
        page_count: u32,
    },
    PdfMerged {
        review_digest: String,
        sha256: String,
        stamp_sha256: String,
        bytes: u64,
        source_page_counts: Vec<u32>,
    },
    PdfTablesExported {
        review_digest: String,
        sha256: String,
        stamp_sha256: String,
        source_sha256: String,
        bytes: u64,
        coverage: sage_protocol::pdf_tables::Coverage,
    },
    EditorWatchCompleted { report: crate::editor_watch::Report },
    ClosedApplication {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
        binding_id: uuid::Uuid,
    },
    OpenedBrowserTab {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
        requested_url: String,
        observed_url: String,
        binding_id: String,
        new_tab: bool,
        #[serde(default)]
        new_window: bool,
        #[serde(default)]
        window_id: u64,
        dispatch_ms: u64,
        navigation_verified_ms: u64,
    },
    BrowserUrlDispatched {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
        requested_url: String,
        binding_id: String,
        dispatch_ms: u64,
    },
    ApplicationControlValue {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
        control_id: String,
        value: crate::domain::ApplicationControlValue,
    },
    ApplicationToggleValue {
        target: crate::application_target::ApplicationTarget,
        process_id: u32,
        binding_id: String,
        control_id: String,
        selector: crate::domain::ElementSelector,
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
        selector: crate::domain::ElementSelector,
        visible: bool,
    },
    FetchedResource {
        url: String,
        status: u16,
        sha256: String,
    },
    PublicResearch {
        request_sha256: String,
        report_sha256: String,
        response_sha256: Vec<String>,
    },
    FileState {
        path: String,
        exists: bool,
        is_file: bool,
        is_directory: bool,
        size: u64,
    },
    DocumentRead {
        path: std::path::PathBuf,
        identity: crate::contracts::FileIdentity,
        sha256: String,
        bytes: u64,
    },
    FileHash {
        path: String,
        sha256: String,
    },
    FilesCompared {
        first: String,
        second: String,
        first_sha256: String,
        second_sha256: String,
        identical: bool,
    },
    FilesSearched {
        root: String,
        root_identity: crate::contracts::FileIdentity,
        query_sha256: String,
        report_sha256: String,
        result_count: u32,
        max_results: u32,
        complete: bool,
    },
    FileMoved {
        source: String,
        destination: String,
        identity: crate::contracts::FileIdentity,
        source_parent_identity: String,
        destination_parent_identity: String,
        sha256: String,
    },
    FileStreamHash {
        path: String,
        channel_id: String,
        producer_node: String,
        file_sha256: String,
        stream_sha256: String,
        bytes: u64,
    },
    FileReadStreamHash {
        path: String,
        channel_id: String,
        producer_node: String,
        output_port: String,
        consumer_node: String,
        file_sha256: String,
        stream_sha256: String,
        bytes: u64,
    },
    ApplicationState {
        application: String,
        running: bool,
    },
    BrowserState {
        url: String,
    },
    ElementState {
        description: String,
        present: bool,
    },
    BrowserControlValue {
        target: crate::browser_target::BrowserTarget,
        selector: crate::domain::ElementSelector,
        value: bool,
    },
    BrowserFieldValue {
        target: crate::browser_target::BrowserTarget,
        selector: crate::domain::ElementSelector,
        value_sha256: String,
    },
    BrowserSelectValue {
        target: crate::browser_target::BrowserTarget,
        selector: crate::domain::ElementSelector,
        option_sha256: String,
    },
    BrowserElementVisibility {
        target: crate::browser_target::BrowserTarget,
        selector: crate::domain::ElementSelector,
        visible: bool,
    },
    BrowserScrollPosition {
        target: crate::browser_target::BrowserTarget,
        scroll_x: f64,
        scroll_y: f64,
    },
    BrowserTabState {
        target: crate::browser_target::BrowserTarget,
        state: crate::domain::BrowserTabState,
    },
    BrowserTabMetadata {
        tab_id: i32,
        window_id: i32,
        operation: crate::domain::BrowserTabOperation,
        state: crate::domain::BrowserTabState,
    },
    BrowserTextFound {
        target: crate::browser_target::BrowserTarget,
        query_sha256: String,
        searched: bool,
        found: bool,
    },
    CommandState {
        exit_code: i32,
    },
    ExternalSuccess {
        marker: String,
        observed: bool,
    },
    UserAnswer {
        received: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    pub observed_at: DateTime<Utc>,
    pub provenance: Provenance,
    pub summary: String,
    pub evidence: Vec<Evidence>,
}

#[async_trait]
pub trait Observer: Send + Sync {
    async fn observe(
        &self,
        proposal: &ActionProposal,
        receipt: &ExecutionReceipt,
    ) -> CoreResult<Observation>;
}

#[derive(Debug, Default)]
pub struct DeterministicObserver;

#[async_trait]
impl Observer for DeterministicObserver {
    async fn observe(
        &self,
        proposal: &ActionProposal,
        receipt: &ExecutionReceipt,
    ) -> CoreResult<Observation> {
        let evidence = match &proposal.expected_outcome {
            ExpectedOutcome::SageFeatureDisabled { .. } => return Err(CoreError::VerificationFailed(
                "Sage settings require an independent settings reader".into(),
            )),
            ExpectedOutcome::FileActivityRead { .. } | ExpectedOutcome::StoredDataInspected => return Err(CoreError::VerificationFailed(
                "Local history requires an independent store reader".into(),
            )),
            ExpectedOutcome::WorkSessionCaptured { .. } => return Err(CoreError::VerificationFailed(
                "Saving a working session requires independent readback of the current sources".into(),
            )),
            ExpectedOutcome::MemorySearch { .. } | ExpectedOutcome::MemoryStored { .. } | ExpectedOutcome::MemoryForgotten { .. } => {
                return Err(CoreError::VerificationFailed("Memory operations require an independent storage observer".into()));
            }
            ExpectedOutcome::DevicePreferencesRead | ExpectedOutcome::DevicePreferencesChanged { .. } => {
                return Err(CoreError::VerificationFailed("Device preferences require an independent storage observer".into()));
            }
            ExpectedOutcome::CompanionItemStored { .. } => return Err(CoreError::VerificationFailed(
                "This transfer requires an authenticated companion receipt".into()
            )),
            ExpectedOutcome::AirDropReported { .. } => return Err(CoreError::VerificationFailed(
                "This share requires readback from the AirDrop adapter".into()
            )),
            ExpectedOutcome::ScheduleCreated { .. } => {
                return Err(CoreError::VerificationFailed("Schedule creation requires an independent storage observer".into()));
            }
            ExpectedOutcome::ModelSettingsRead | ExpectedOutcome::ModelSettingsSelected { .. } => {
                return Err(CoreError::VerificationFailed("Model settings require an independent storage observer".into()));
            }
            ExpectedOutcome::ConversationOpened { .. } | ExpectedOutcome::ConversationSearch { .. } | ExpectedOutcome::ConversationUpdated { .. } => {
                return Err(CoreError::VerificationFailed("Conversation operations require an independent storage observer".into()));
            }
            ExpectedOutcome::ApplicationCapabilities { .. } => {
                return Err(CoreError::VerificationFailed("Installed app capability lookup requires fresh native evidence".into()));
            }
            ExpectedOutcome::AudioOutputChanged { .. } => {
                return Err(CoreError::VerificationFailed(
                    "Audio output requires an independent live audio observer".into(),
                ));
            }
            ExpectedOutcome::BrowserInspected { .. } => {
                return Err(CoreError::VerificationFailed(
                    "Paired-page inspection requires the live browser observer".into(),
                ));
            }
            ExpectedOutcome::BrowserTextFound { .. } => {
                return Err(CoreError::VerificationFailed(
                    "Paired-page text search requires the live browser observer".into(),
                ));
            }
            ExpectedOutcome::DirectoryPage {
                path,
                page_size,
                cursor,
            } => {
                let fresh = crate::execution::directory::inspect(
                    None,
                    path.clone(),
                    *page_size,
                    cursor.clone(),
                    None,
                )
                .await?;
                let returned: crate::execution::directory::DirectoryPage =
                    serde_json::from_value(receipt.transient_data.clone())?;
                let before: Option<crate::contracts::FileIdentity> = serde_json::from_str(
                    proposal.metadata.get("file_precondition").ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Prepared directory identity is missing".into(),
                        )
                    })?,
                )?;
                if fresh != returned || before.as_ref() != Some(&fresh.directory_identity) {
                    return Err(CoreError::VerificationFailed(
                        "Directory result differs from the fresh independent listing".into(),
                    ));
                }
                vec![Evidence::DirectoryPage {
                    path: fresh.path.clone(),
                    page_size: *page_size,
                    cursor: cursor.clone(),
                    page_sha256: fresh.digest()?,
                    snapshot_sha256: fresh.snapshot_sha256,
                    total_entries: fresh.total_entries,
                }]
            }
            ExpectedOutcome::FilesSearched {
                root,
                root_identity,
                query_sha256,
                max_results,
            } => {
                if !matches!(receipt.executor.as_str(), "native-os-executor" | "recovery") {
                    return Err(CoreError::VerificationFailed(
                        "File search receipt came from an unexpected executor".into(),
                    ));
                }
                let returned: crate::execution::search::SearchReport =
                    serde_json::from_value(receipt.transient_data.clone())?;
                if returned.version != 1
                    || returned.root != root.to_string_lossy()
                    || returned.root_identity != *root_identity
                    || returned.query_sha256 != *query_sha256
                    || returned.max_results != *max_results
                    || returned.results.len() > *max_results as usize
                {
                    return Err(CoreError::VerificationFailed(
                        "File search result does not match its prepared query and scope".into(),
                    ));
                }
                let crate::domain::Action::SearchFiles {
                    query: search_query,
                    filter,
                    ..
                } = &proposal.action
                else {
                    return Err(CoreError::VerificationFailed(
                        "Prepared search outcome belongs to another operation".into(),
                    ));
                };
                let fresh = crate::execution::search::inspect(
                    None,
                    root.clone(),
                    search_query.clone(),
                    *max_results,
                    filter.clone(),
                )
                .await?;
                if fresh != returned {
                    return Err(CoreError::VerificationFailed(
                        "Fresh file search differs from the execution result".into(),
                    ));
                }
                let report_sha256 = fresh.digest()?;
                vec![Evidence::FilesSearched {
                    root: root.to_string_lossy().into_owned(),
                    root_identity: fresh.root_identity,
                    query_sha256: fresh.query_sha256,
                    report_sha256,
                    result_count: fresh.results.len() as u32,
                    max_results: fresh.max_results,
                    complete: fresh.complete,
                }]
            }
            ExpectedOutcome::SignedApplication { .. }
            | ExpectedOutcome::OpenedUserFolder { .. }
            | ExpectedOutcome::OpenedLocalItem { .. }
            | ExpectedOutcome::DocumentImageInserted { .. }
            | ExpectedOutcome::EditorLineWrap { .. }
            | ExpectedOutcome::ClosedApplication { .. }
            | ExpectedOutcome::OpenedBrowserTab { .. }
            | ExpectedOutcome::BrowserUrlDispatched { .. } => {
                return Err(CoreError::VerificationFailed(
                    "A fresh signed application observation is required".into(),
                ));
            }
            ExpectedOutcome::BrowserDownloadCompleted { .. } => {
                return Err(CoreError::VerificationFailed(
                    "A fresh Chrome download and destination file observation is required".into(),
                ));
            }
            ExpectedOutcome::BrowserFormInspected { .. } | ExpectedOutcome::BrowserFormFilled { .. } => {
                return Err(CoreError::VerificationFailed("Fresh paired form verification is required.".into()));
            }
            ExpectedOutcome::PdfMatchShown { .. } => {
                return Err(CoreError::VerificationFailed(
                    "A fresh visible, highlighted PDF passage observation is required".into(),
                ));
            }
            ExpectedOutcome::ImagePdfCreated { .. } | ExpectedOutcome::PdfMerged { .. } =>
                return crate::pdf_assembly::observe(proposal, receipt).await,
            ExpectedOutcome::PdfTablesExported { .. } => return crate::pdf_tables::observe(proposal, receipt).await,
            ExpectedOutcome::DocumentReviewPublished { .. } => return crate::document_review::observe(proposal, receipt).await,
            ExpectedOutcome::EditorWatchCompleted { .. } => vec![Evidence::EditorWatchCompleted {
                report: serde_json::from_value(receipt.transient_data.clone())?,
            }],
            ExpectedOutcome::FolderOrganization { .. } => vec![crate::folder_organization::observe(proposal, receipt, None).await?],
            ExpectedOutcome::ApplicationControlValue { .. } => {
                return Err(CoreError::VerificationFailed(
                    "A fresh signed accessibility-control observation is required".into(),
                ));
            }
            ExpectedOutcome::ApplicationToggleValue { .. } => {
                return Err(CoreError::VerificationFailed(
                    "A fresh bound native Boolean control observation is required".into(),
                ));
            }
            ExpectedOutcome::ApplicationWindowChanged { .. } => {
                return Err(CoreError::VerificationFailed(
                    "A fresh signed application window-state observation is required".into(),
                ));
            }
            ExpectedOutcome::ApplicationTextValue { .. }
            | ExpectedOutcome::ApplicationEdited { .. } => {
                return Err(CoreError::VerificationFailed(
                    "A fresh signed text-field value-digest observation is required".into(),
                ));
            }
            ExpectedOutcome::ApplicationElementVisibility { .. } => {
                return Err(CoreError::VerificationFailed(
                    "A fresh signed application UI observation is required".into(),
                ));
            }
            ExpectedOutcome::PublicResearch { request_sha256 } => {
                vec![crate::public_research::observe(&proposal.action, request_sha256, receipt)?]
            }
            ExpectedOutcome::PublicResource { url } => {
                let document: crate::network::FetchedResource =
                    serde_json::from_value(receipt.transient_data.clone())?;
                document.validate()?;
                if receipt.executor != "network-broker" || document.url != *url {
                    return Err(CoreError::VerificationFailed(
                        "HTTP evidence belongs to another resource".into(),
                    ));
                }
                vec![Evidence::FetchedResource {
                    url: document.url,
                    status: document.status,
                    sha256: document.sha256,
                }]
            }
            ExpectedOutcome::BrowserScrolled { .. } => {
                return Err(CoreError::ExecutorUnavailable(
                    "Browser scroll verification requires a fresh paired-browser readback".into(),
                ));
            }
            ExpectedOutcome::BrowserTabControlled { .. } => {
                return Err(CoreError::ExecutorUnavailable(
                    "Browser tab-control verification requires a fresh paired-browser readback"
                        .into(),
                ));
            }
            ExpectedOutcome::Condition { condition } => {
                let evidence = match (condition, &proposal.action) {
                    (
                        Condition::FileAbsent { path },
                        crate::domain::Action::DeleteFile { path: action_path },
                    ) if path == action_path => {
                        let expected_parent = proposal
                            .metadata
                            .get("file_parent_identity")
                            .filter(|identity| !identity.is_empty())
                            .cloned()
                            .ok_or_else(|| {
                                CoreError::VerificationFailed(
                                    "Prepared delete parent identity is missing".into(),
                                )
                            })?;
                        let target = path.clone();
                        crate::execution::io::bounded_read(move |_| {
                            let pinned = crate::execution::files::PinnedPath::open(&target)?;
                            if pinned.parent_identity()? != expected_parent
                                || pinned.snapshot_identity()?.is_some()
                            {
                                return Err(CoreError::VerificationFailed(
                                    "Deleted path or its parent no longer matches the prepared target".into(),
                                ));
                            }
                            Ok(Evidence::FileState {
                                path: target.to_string_lossy().into_owned(),
                                exists: false,
                                is_file: false,
                                is_directory: false,
                                size: 0,
                            })
                        })
                        .await?
                    }
                    _ => observe_condition(condition).await?,
                };
                vec![evidence]
            }
            ExpectedOutcome::FileContains { path, sha256 } => {
                let observed_hash = match &proposal.action {
                    crate::domain::Action::CopyFile { destination, .. } if destination == path => {
                        let expected_parent = proposal
                            .metadata
                            .get("file_parent_identity")
                            .filter(|identity| !identity.is_empty())
                            .cloned()
                            .ok_or_else(|| {
                                CoreError::VerificationFailed(
                                    "Prepared copy destination parent identity is missing".into(),
                                )
                            })?;
                        let target = path.clone();
                        crate::execution::io::bounded_read(move |_| {
                            let pinned = crate::execution::files::PinnedPath::open(&target)?;
                            if pinned.parent_identity()? != expected_parent {
                                return Err(CoreError::VerificationFailed(
                                    "Copy destination parent changed after dispatch".into(),
                                ));
                            }
                            pinned.digest(crate::execution::files::MAX_BYTES)
                        })
                        .await?
                    }
                    _ => hash_file(path).await?,
                };
                if observed_hash != *sha256 {
                    return Err(CoreError::VerificationFailed(
                        "Fresh file contents differ from the prepared expected hash".into(),
                    ));
                }
                vec![Evidence::FileHash {
                    path: path.to_string_lossy().into_owned(),
                    sha256: observed_hash,
                }]
            }
            ExpectedOutcome::DocumentRead { path, identity, maximum_bytes } => {
                if matches!(proposal.action, crate::domain::Action::ReadImageText { .. }) {
                    crate::document_worker_process::image_text::validate_receipt(&receipt.transient_data)?;
                }
                vec![crate::document_set::verify_read(path, identity, *maximum_bytes, receipt).await?]
            }
            ExpectedOutcome::FilesCompared {
                first,
                second,
                first_sha256,
                second_sha256,
                first_parent_identity,
                second_parent_identity,
            } => {
                if receipt.executor != "native-os-executor" {
                    return Err(CoreError::VerificationFailed(
                        "File comparison receipt came from an unexpected executor".into(),
                    ));
                }
                let first_path = first.clone();
                let second_path = second.clone();
                let first_parent = first_parent_identity.clone();
                let second_parent = second_parent_identity.clone();
                let (observed_first, observed_second) =
                    crate::execution::io::bounded_read(move |_| {
                        let first_file = crate::execution::files::PinnedPath::open(&first_path)?;
                        let second_file = crate::execution::files::PinnedPath::open(&second_path)?;
                        if first_file.parent_identity()? != first_parent
                            || second_file.parent_identity()? != second_parent
                        {
                            return Err(CoreError::VerificationFailed(
                                "A compared file parent changed after dispatch".into(),
                            ));
                        }
                        Ok((
                            first_file.digest(crate::execution::files::MAX_BYTES)?,
                            second_file.digest(crate::execution::files::MAX_BYTES)?,
                        ))
                    })
                    .await?;
                if observed_first != *first_sha256 || observed_second != *second_sha256 {
                    return Err(CoreError::VerificationFailed(
                        "A compared file changed after preparation".into(),
                    ));
                }
                vec![Evidence::FilesCompared {
                    first: first.to_string_lossy().into_owned(),
                    second: second.to_string_lossy().into_owned(),
                    first_sha256: observed_first.clone(),
                    second_sha256: observed_second.clone(),
                    identical: observed_first == observed_second,
                }]
            }
            ExpectedOutcome::FileMoved {
                source,
                destination,
                identity: expected_identity,
                source_parent_identity,
                destination_parent_identity,
                sha256: expected_sha256,
            } => {
                if receipt.executor != "native-os-executor"
                    || receipt
                        .transient_data
                        .get("sha256")
                        .and_then(serde_json::Value::as_str)
                        != Some(expected_sha256)
                {
                    return Err(CoreError::VerificationFailed(
                        "File move receipt does not match the prepared operation".into(),
                    ));
                }
                let source_path = source.clone();
                let destination_path = destination.clone();
                let expected_identity = expected_identity.clone();
                let source_parent = source_parent_identity.clone();
                let destination_parent = destination_parent_identity.clone();
                let expected_sha = expected_sha256.clone();
                let (
                    observed_source_parent,
                    observed_destination_parent,
                    observed_identity,
                    sha256,
                ) = crate::execution::io::bounded_read(move |_| {
                    let source_file = crate::execution::files::PinnedPath::open(&source_path)?;
                    let destination_file =
                        crate::execution::files::PinnedPath::open(&destination_path)?;
                    let observed_source_parent = source_file.parent_identity()?;
                    let observed_destination_parent = destination_file.parent_identity()?;
                    if observed_source_parent != source_parent
                        || observed_destination_parent != destination_parent
                        || source_file.snapshot_identity()?.is_some()
                    {
                        return Err(CoreError::VerificationFailed(
                            "Move source or parent state differs from the prepared operation"
                                .into(),
                        ));
                    }
                    let observed_identity =
                        destination_file.snapshot_identity()?.ok_or_else(|| {
                            CoreError::VerificationFailed(
                                "Move destination is absent after dispatch".into(),
                            )
                        })?;
                    if observed_identity != expected_identity {
                        return Err(CoreError::VerificationFailed(
                            "Move destination does not preserve the source identity".into(),
                        ));
                    }
                    let sha256 = destination_file.digest(crate::execution::files::MAX_BYTES)?;
                    if sha256 != expected_sha {
                        return Err(CoreError::VerificationFailed(
                            "Move destination content changed after dispatch".into(),
                        ));
                    }
                    Ok((
                        observed_source_parent,
                        observed_destination_parent,
                        observed_identity,
                        sha256,
                    ))
                })
                .await?;
                vec![Evidence::FileMoved {
                    source: source.to_string_lossy().into_owned(),
                    destination: destination.to_string_lossy().into_owned(),
                    identity: observed_identity,
                    source_parent_identity: observed_source_parent,
                    destination_parent_identity: observed_destination_parent,
                    sha256,
                }]
            }
            ExpectedOutcome::FileMatchesStream {
                path,
                channel_id,
                producer_node,
                maximum_bytes,
            } => {
                let stream_channel_id = receipt
                    .transient_data
                    .get("stream_channel_id")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Streamed write receipt has no channel identity".into(),
                        )
                    })?;
                let stream_producer_node = receipt
                    .transient_data
                    .get("stream_producer_node")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Streamed write receipt has no producer identity".into(),
                        )
                    })?;
                let stream_sha256 = receipt
                    .transient_data
                    .get("stream_sha256")
                    .and_then(serde_json::Value::as_str)
                    .filter(|digest| valid_sha256(digest))
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Streamed write receipt has no valid content digest".into(),
                        )
                    })?;
                let bytes = receipt
                    .transient_data
                    .get("bytes_written")
                    .and_then(serde_json::Value::as_u64)
                    .filter(|bytes| {
                        *maximum_bytes > 0
                            && *maximum_bytes <= crate::execution::files::MAX_BYTES
                            && *bytes <= *maximum_bytes
                    })
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Streamed write receipt has no valid byte count".into(),
                        )
                    })?;
                let (file_sha256, file_bytes) = hash_file_with_size(path).await?;
                if receipt.executor != "native-os-executor"
                    || stream_channel_id != channel_id
                    || stream_producer_node != producer_node
                    || file_sha256 != stream_sha256
                    || file_bytes != bytes
                {
                    return Err(CoreError::VerificationFailed(
                        "Fresh file contents do not match the completed input stream".into(),
                    ));
                }
                vec![Evidence::FileStreamHash {
                    path: path.to_string_lossy().into_owned(),
                    channel_id: channel_id.clone(),
                    producer_node: producer_node.clone(),
                    file_sha256,
                    stream_sha256: stream_sha256.to_owned(),
                    bytes: file_bytes,
                }]
            }
            ExpectedOutcome::FileReadMatchesStream {
                path,
                channel_id,
                producer_node,
                output_port,
                consumer_node,
                maximum_bytes,
            } => {
                let receipt_text = |field: &str| {
                    receipt
                        .transient_data
                        .get(field)
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| {
                            CoreError::VerificationFailed(format!(
                                "Streamed read receipt has no {field}"
                            ))
                        })
                };
                let stream_channel_id = receipt_text("stream_channel_id")?;
                let stream_producer_node = receipt_text("stream_producer_node")?;
                let stream_output_port = receipt_text("stream_output_port")?;
                let stream_consumer_node = receipt_text("stream_consumer_node")?;
                let stream_sha256 = receipt_text("stream_sha256")?;
                let bytes = receipt
                    .transient_data
                    .get("bytes_read")
                    .and_then(serde_json::Value::as_u64)
                    .filter(|bytes| *maximum_bytes > 0 && *bytes <= *maximum_bytes)
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Streamed read receipt has no valid byte count".into(),
                        )
                    })?;
                let (file_sha256, file_bytes) = hash_file_with_size(path).await?;
                if receipt.executor != "native-os-executor"
                    || stream_channel_id != channel_id
                    || stream_producer_node != producer_node
                    || stream_output_port != output_port
                    || stream_consumer_node != consumer_node
                    || !valid_sha256(stream_sha256)
                    || file_sha256 != stream_sha256
                    || file_bytes != bytes
                {
                    return Err(CoreError::VerificationFailed(
                        "Fresh source file differs from the completed output stream".into(),
                    ));
                }
                vec![Evidence::FileReadStreamHash {
                    path: path.to_string_lossy().into_owned(),
                    channel_id: channel_id.clone(),
                    producer_node: producer_node.clone(),
                    output_port: output_port.clone(),
                    consumer_node: consumer_node.clone(),
                    file_sha256,
                    stream_sha256: stream_sha256.to_owned(),
                    bytes: file_bytes,
                }]
            }
            ExpectedOutcome::CommandExit { .. } => {
                let code = receipt
                    .transient_data
                    .get("exit_code")
                    .and_then(serde_json::Value::as_i64)
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "sandbox worker did not return a structured exit code".into(),
                        )
                    })?;
                vec![Evidence::CommandState {
                    exit_code: code as i32,
                }]
            }
            ExpectedOutcome::ExternalSuccess { marker } => vec![Evidence::ExternalSuccess {
                marker: marker.clone(),
                observed: receipt
                    .transient_data
                    .get("external_success")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            }],
            ExpectedOutcome::UserAnswered => vec![Evidence::UserAnswer {
                received: receipt
                    .transient_data
                    .get("user_answered")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            }],
        };
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance {
                source: ProvenanceSource::SageCore,
                trust: crate::domain::TrustClass::Observation,
                source_id: Some(proposal.id.to_string()),
                parent_ids: Vec::new(),
            },
            summary: summarize(&evidence),
            evidence,
        })
    }
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

async fn observe_condition(condition: &Condition) -> CoreResult<Evidence> {
    match condition {
        Condition::FileExists { path }
        | Condition::FolderExists { path }
        | Condition::FileAbsent { path } => {
            let exists = tokio::fs::try_exists(path).await?;
            let metadata = if exists {
                Some(tokio::fs::metadata(path).await?)
            } else {
                None
            };
            Ok(Evidence::FileState {
                path: path.to_string_lossy().into_owned(),
                exists,
                is_file: metadata.as_ref().is_some_and(|value| value.is_file()),
                is_directory: metadata.as_ref().is_some_and(|value| value.is_dir()),
                size: metadata.as_ref().map_or(0, std::fs::Metadata::len),
            })
        }
        _ => Err(CoreError::ExecutorUnavailable(
            "A fresh platform/browser observation is required.".into(),
        )),
    }
}

async fn hash_file(path: &Path) -> CoreResult<String> {
    let path = path.to_path_buf();
    crate::execution::io::bounded_read(move |_| crate::execution::files::hash_file(&path)).await
}

async fn hash_file_with_size(path: &Path) -> CoreResult<(String, u64)> {
    let path = path.to_path_buf();
    crate::execution::io::bounded_read(move |_| crate::execution::files::hash_file_with_size(&path))
        .await
}

fn summarize(evidence: &[Evidence]) -> String {
    evidence
        .iter()
        .map(|item| match item {
            Evidence::MemorySearch { .. } => "Verified a bounded scoped memory search".into(),
            Evidence::MemoryState { id, digest } => format!("Verified memory {id}: {}", if digest.is_some() { "stored" } else { "forgotten" }),
            Evidence::DevicePreferences { state } => format!("Verified device preference revision {}", state.revision),
            Evidence::CompanionStorageReceipt { review, .. } => format!(
                "{} reported verified storage of {} bytes", review.name, review.bytes
            ),
            Evidence::AirDropReport { .. } => crate::airdrop::OS_REPORTED.into(),
            Evidence::ScheduleCreated { id,.. } => format!("Verified saved schedule {id}"),
            Evidence::ModelSettings { state } => format!("Verified model settings revision {}",state.revision),
            Evidence::ConversationView { .. } => "Verified the requested conversation is visible in Sage".into(),
            Evidence::ConversationSearch { .. } => "Verified a bounded conversation metadata search".into(),
            Evidence::ConversationState { state } => format!("Conversation {:?}: pinned={}, archived={}", state.title, state.pinned, state.archived),
            Evidence::ApplicationCapabilities { .. } => "Verified matching installed app declarations and controls".into(),
            Evidence::FileActivity { .. } => "Verified the scoped file activity page".into(),
            Evidence::StoredDataInventory { .. } => "Verified the local data inventory".into(),
            Evidence::SageFeatureDisabled { feature } => format!("Verified that {} is off", feature.label()),
            Evidence::WorkSessionCaptured { .. } => "Verified the saved working-session metadata".into(),
            Evidence::DocumentReviewPublished { source_count, .. } => format!("Verified the saved Markdown review and {source_count} source identities"),
            Evidence::ApplicationWindowState {target,state,..} => format!("Verified window in {} is {}",target.identifier,if state.minimized {"minimized"}else{"restored"}),
            Evidence::AudioOutputState { state, .. } => state.summary(),
            Evidence::DirectoryPage {
                path,
                total_entries,
                ..
            } => format!("Verified directory page from {total_entries} entries in {path}"),
            Evidence::SignedApplication { target, process_id } => format!(
                "Signed application {} at {}, process {}",
                target.identifier, target.bundle_path, process_id
            ),
            Evidence::OpenedUserFolder { target, folder, .. } => format!(
                "Observed the {folder:?} folder in a visible window of {}", target.identifier
            ),
            Evidence::OpenedLocalItem { process_id, .. } => format!("Observed the exact local item in signed process {process_id}"),
            Evidence::DocumentImageInserted { process_id, .. } => format!("Observed the inserted image in the reviewed document of signed process {process_id}"),
            Evidence::EditorLineWrap { process_id, .. } => format!("Observed the reviewed wrapping command in signed process {process_id}"),
            Evidence::BrowserDownloadCompleted { bytes, .. } => format!("Verified a completed Chrome download of {bytes} bytes"),
            Evidence::PdfMatchShown { page, .. } => format!("Verified the highlighted PDF match on page {page}"),
            Evidence::ImagePdfCreated { page_count, .. } => format!("Verified the ordered PDF with {page_count} pages"),
            Evidence::PdfMerged { source_page_counts, .. } =>
                format!("Verified page order across {} source PDFs", source_page_counts.len()),
            Evidence::PdfTablesExported { coverage, .. } => format!("Verified {} tables in the saved workbook", coverage.table_count()),
            Evidence::EditorWatchCompleted { report } => report.summary(),
            Evidence::FolderOrganization { .. } => "Verified the proposed file moves against the folder".into(),
            Evidence::ClosedApplication { target, process_id, .. } => format!(
                "Verified {} process {} exited normally", target.identifier, process_id),
            Evidence::OpenedBrowserTab { observed_url, .. } => format!("Verified a new browser tab at {observed_url}"),
            Evidence::BrowserUrlDispatched { target, requested_url, .. } => format!(
                "Sent {requested_url} to signed {} at {}",
                target.identifier, target.bundle_path
            ),
            Evidence::ApplicationControlValue {
                target,
                control_id,
                value,
                ..
            } => format!(
                "Application control {} on {} now reads {}",
                control_id,
                target.identifier,
                serde_json::to_string(value).unwrap_or_else(|_| "[invalid]".into())
            ),
            Evidence::ApplicationElementVisibility { target, selector, visible, .. } => format!(
                "Observed {} labeled {} as {} in {}; this UI transition does not verify an external commitment",
                selector.role.as_deref().unwrap_or("element"),
                selector.label.as_deref().unwrap_or("unlabeled"),
                if *visible { "visible" } else { "hidden" },
                target.identifier,
            ),
            Evidence::ApplicationToggleValue { target, selector, value, .. } => format!(
                "Observed {} labeled {} as {} in {}; external commitments remain unverified",
                selector.role.as_deref().unwrap_or("toggle"),
                selector.label.as_deref().unwrap_or("unlabeled"),
                if *value { "on" } else { "off" }, target.identifier,
            ),
            Evidence::ApplicationEdited { target, operation, .. } => format!("Verified {} in {}", operation.label(), target.identifier),
            Evidence::ApplicationTextValue {
                target,
                control_id,
                value_sha256,
                selection_location,
                selection_length,
                ..
            } => format!(
                "Application text field {} on {} matches approved digest {} with cursor at {} and selection length {}",
                control_id, target.identifier, value_sha256, selection_location, selection_length
            ),
            Evidence::PublicResearch { .. } => "Verified bounded public research excerpts".into(),
            Evidence::FetchedResource { url, status, .. } => {
                format!("Fetched {url}; HTTP {status}")
            }
            Evidence::FileState {
                path, exists, size, ..
            } => {
                format!("file state: {path}, exists={exists}, size={size}")
            }
            Evidence::FileHash { path, sha256 } => {
                format!("file hash: {path}, sha256={sha256}")
            }
            Evidence::DocumentRead { path, bytes, .. } => {
                format!("Verified the {bytes} source bytes for {}", path.display())
            }
            Evidence::FilesCompared {
                first,
                second,
                identical,
                ..
            } => format!("compared {first} and {second}; identical={identical}"),
            Evidence::FilesSearched {
                root,
                result_count,
                complete,
                ..
            } => format!(
                "searched {root}; matches={result_count}; complete={complete}"
            ),
            Evidence::FileMoved {
                source,
                destination,
                sha256,
                ..
            } => format!("moved {source} to {destination}; sha256={sha256}"),
            Evidence::FileStreamHash {
                path,
                channel_id,
                producer_node,
                bytes,
                ..
            } => format!(
                "streamed file {path} received {bytes} bytes from {producer_node} via {channel_id}"
            ),
            Evidence::FileReadStreamHash {
                path,
                channel_id,
                producer_node,
                consumer_node,
                bytes,
                ..
            } => format!(
                "streamed {bytes} bytes from {path} at {producer_node} to {consumer_node} via {channel_id}"
            ),
            Evidence::ApplicationState {
                application,
                running,
            } => {
                format!("application state: {application}, running={running}")
            }
            Evidence::BrowserState { url } => format!("browser URL: {url}"),
            Evidence::BrowserInspection { target, .. } => format!("inspected paired document at {}", target.url),
            Evidence::BrowserFormInspected { .. } => "Inspected the paired form".into(),
            Evidence::BrowserFormFilled { field_count, .. } => format!("Verified {field_count} form values"),
            Evidence::BrowserControlValue {
                target,
                selector,
                value,
            } => format!(
                "browser control {:?} on {} is {value}",
                selector,
                target.origin
            ),
            Evidence::BrowserFieldValue {
                target,
                selector,
                value_sha256,
            } => format!(
                "browser field {:?} on {} has approved value digest {}",
                selector,
                target.origin,
                value_sha256.chars().take(12).collect::<String>()
            ),
            Evidence::BrowserSelectValue {
                target,
                selector,
                option_sha256,
            } => format!(
                "browser dropdown {:?} on {} has approved option digest {}",
                selector,
                target.origin,
                option_sha256.chars().take(12).collect::<String>()
            ),
            Evidence::BrowserScrollPosition {
                target,
                scroll_x,
                scroll_y,
            } => format!(
                "paired browser scroll position on {} is ({scroll_x:.1}, {scroll_y:.1})",
                target.origin
            ),
            Evidence::BrowserTabState { target, state } => format!(
                "paired browser tab state on {} is {state:?}",
                target.origin
            ),
            Evidence::BrowserTabMetadata {
                tab_id,
                window_id,
                operation,
                state,
            } => format!(
                "Chrome tab {tab_id} in window {window_id} completed {operation:?} navigation metadata readback: {state:?}"
            ),
            Evidence::BrowserTextFound {
                target,
                query_sha256,
                searched,
                found,
            } => format!(
                "paired page text search on {} searched={searched}, found={found}, query digest {}",
                target.origin,
                query_sha256.chars().take(12).collect::<String>()
            ),
            Evidence::BrowserElementVisibility { target, selector, visible } => format!(
                "browser UI element {:?} on {} has visible={visible}; external website effects are not verified",
                selector, target.origin
            ),
            Evidence::ElementState {
                description,
                present,
            } => {
                format!("element: {description}, present={present}")
            }
            Evidence::CommandState { exit_code } => format!("command exit code: {exit_code}"),
            Evidence::ExternalSuccess { marker, observed } => {
                format!("external marker {marker}, observed={observed}")
            }
            Evidence::UserAnswer { received } => format!("user answered={received}"),
        })
        .collect::<Vec<_>>()
        .join("; ")
}
