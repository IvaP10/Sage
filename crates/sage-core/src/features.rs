//! The feature registry is shared by discovery and validation. Adding a tool
//! requires a concrete schema, an execution boundary and a trusted verifier.
use crate::domain::{BrowserScrollDirection, BrowserTabOperation};
use crate::model::ToolDescriptor;
use crate::{CoreError, CoreResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::OnceLock;

/// Independent validation for the closed built-in schema set. The model's
/// grammar and a provider's "strict" setting are never an enforcement point.
pub fn validate(action: &crate::domain::Action) -> CoreResult<()> {
    use crate::domain::Action;
    let bounded = |s: &str| max_text(s, 4096);
    let path = |p: &std::path::Path| p.to_str().is_some_and(bounded);
    if let Action::OpenBrowserTab { url, .. } = action {
        let canonical = crate::browser_launch::url(url).map_err(|_| {
            CoreError::InvalidAction(
                "open_browser_tab needs a public HTTPS URL or fixed Chrome page".into(),
            )
        })?;
        if canonical.as_str() != url {
            return Err(CoreError::InvalidAction(
                "open_browser_tab URL is not canonical; include the trailing slash after a bare hostname".into(),
            ));
        }
    }
    let valid = match action {
        Action::OpenConversation { .. } => crate::conversation_navigation::validate(action).is_ok(),
        Action::SearchMemories { .. }
        | Action::RememberMemory { .. }
        | Action::UpdateMemory { .. }
        | Action::ForgetMemory { .. } => crate::memory_control::validate(action).is_ok(),
        Action::InspectDevicePreferences {}
        | Action::SaveDevicePreference { .. }
        | Action::ForgetDevicePreference { .. } => crate::device_control::validate(action).is_ok(),
        Action::ShareWithCompanion { .. } | Action::ShareWithDevice { .. } => {
            cfg!(target_os = "macos") && crate::companion_share::validate(action).is_ok()
        }
        Action::CreateSchedule { schedule } => schedule.validate().is_ok(),
        Action::InspectModelConnections {} | Action::SelectModelConnection { .. } => {
            crate::model_control::validate(action).is_ok()
        }
        Action::SearchConversations { .. } | Action::UpdateConversation { .. } => {
            crate::conversation_control::validate(action).is_ok()
        }
        Action::ControlApplicationWindow {
            application,
            window_title,
            ..
        } => {
            cfg!(target_os = "macos")
                && application.as_ref().is_none_or(|value| {
                    !value.is_empty()
                        && value.len() <= 256
                        && !value.starts_with("browser:")
                        && !value.chars().any(char::is_control)
                })
                && window_title.as_ref().is_none_or(|value| {
                    !value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
                })
        }
        Action::ChangeSetting { .. } => {
            cfg!(target_os = "macos")
                && crate::system_audio::AudioRequest::from_action(action).is_ok()
        }
        Action::FetchPublic { url, max_bytes } => {
            bounded(url) && (1..=1_048_576).contains(max_bytes)
        }
        Action::ResearchPublic { .. } => crate::public_research::Target::from_action(action).is_ok(),
        Action::ReadFile { path: p, max_bytes } => path(p) && (1..=16_777_216).contains(max_bytes),
        Action::ReadImageText { path: p } => {
            cfg!(target_os = "macos")
                && p.to_str().is_some_and(|value| bounded(value) && !value.chars().any(char::is_control))
                && p.is_absolute()
                && crate::document_worker_process::image_text::ImageFormat::for_path(p).is_some()
        }
        Action::ReadDocuments { sources } => crate::document_set::validate_inputs(sources).is_ok(),
        Action::RestoreWorkSession { session } => cfg!(target_os = "macos") && session.validate().is_ok(),
        Action::SaveWorkSession { capture } => cfg!(target_os = "macos") && capture.validate().is_ok(),
        Action::InspectFileActivity { activity } => activity.validate().is_ok(),
        Action::InspectStoredData {} => true,
        Action::DisableSageFeature { .. } => cfg!(target_os = "macos"),
        Action::OrganizeFolder { organization } => organization.validate().is_ok(),
        Action::ListDirectory {
            path: p,
            page_size,
            cursor,
        } => {
            path(p)
                && (1..=crate::execution::directory::MAX_PAGE_ENTRIES).contains(page_size)
                && cursor.as_ref().is_none_or(|cursor| bounded(cursor))
        }
        Action::SearchFiles {
            root,
            query,
            max_results,
            filter,
        } => {
            path(root)
                && root.to_str().is_some_and(|value| {
                    value.len() <= crate::execution::search::MAX_ROOT_BYTES
                        && !value.chars().any(char::is_control)
                })
                && crate::execution::search::argument_issue(query, filter.as_ref(), *max_results)
                    .is_none()
        }
        Action::WriteFile {
            path: p, content, ..
        } => path(p) && content.len() <= 1_048_576,
        Action::CopyFile {
            source,
            destination,
        } => path(source) && path(destination) && source != destination,
        Action::CompareFiles { first, second } => path(first) && path(second),
        Action::MoveFile {
            source,
            destination,
        } => {
            cfg!(target_os = "macos") && path(source) && path(destination) && source != destination
        }
        Action::DeleteFile { path: p } => path(p),
        Action::CreateFolder { path: p } => path(p),
        Action::InspectBrowserPage {} => true,
        Action::InspectBrowserForm {} => cfg!(target_os = "macos"),
        Action::FillBrowserForm { snapshot_id, answers } => {
            cfg!(target_os = "macos") && crate::browser_form::valid_input(*snapshot_id, answers)
        }
        Action::SearchBrowserPage { selector, query } => {
            browser_semantic_selector(selector, &["textbox", "searchbox", "combobox"])
                && max_text(query, 4096)
        }
        Action::FindBrowserText { query } => {
            max_text(query, 128) && !query.chars().any(char::is_control)
        }
        Action::OpenApplication { application } | Action::CloseApplication { application } => {
            bounded(application)
        }
        Action::EditApplication { application, .. } => {
            cfg!(target_os = "macos")
                && application.as_deref().is_none_or(|application| {
                    bounded(application)
                        && application.len() <= 256
                        && !application.starts_with("browser:")
                        && !application.chars().any(char::is_control)
                })
        }
        Action::OpenUserFolder { application, .. } => {
            cfg!(target_os = "macos") && application == "com.apple.finder"
        }
        Action::OpenLocalItem { path, application } => {
            cfg!(target_os = "macos")
                && crate::local_item_open::validate_input(path, application.as_deref()).is_ok()
        }
        Action::InsertDocumentImage { application } => {
            cfg!(target_os = "macos") && crate::document_image::valid_application(application)
        }
        Action::SetEditorLineWrap { application, .. } => {
            cfg!(target_os = "macos") && crate::editor_line_wrap::valid_application(application)
        }
        action @ Action::ShowPdfMatch { .. } => {
            cfg!(target_os = "macos") && crate::pdf_navigation::validate(action).is_ok()
        }
        action @ (Action::ComposeImagePdf { .. } | Action::MergePdfDocuments { .. }) => {
            cfg!(target_os = "macos") && crate::pdf_assembly::validate(action).is_ok()
        }
        action @ Action::ExportPdfTables { .. } => {
            cfg!(target_os = "macos") && crate::pdf_tables::validate(action).is_ok()
        }
        Action::ReviewDocumentCollection { review } => cfg!(target_os = "macos") && review.validate().is_ok(),
        Action::WatchEditor { seconds, focus } => {
            cfg!(target_os = "macos") && crate::editor_watch::valid_input(*seconds, focus.as_deref())
        }
        Action::WatchBrowserDownload {
            selector,
            wait_seconds,
        } => {
            cfg!(target_os = "macos")
                && crate::browser_download::validate_input(selector, *wait_seconds).is_ok()
        }
        Action::InspectApplication { application } => {
            cfg!(target_os = "macos")
                && bounded(application)
                && application.len() <= 256
                && !application.starts_with("browser:")
        }
        action @ Action::FindApplicationCapabilities { .. } => {
            cfg!(target_os = "macos") && crate::application_capabilities::Query::from_action(action).is_ok()
        }
        Action::OpenBrowserTab {
            application, url, ..
        } => {
            cfg!(target_os = "macos")
                && application == "com.google.Chrome"
                && bounded(application)
                && application.len() <= 256
                && crate::browser_launch::url(url).is_ok_and(|parsed| parsed.as_str() == url)
        }
        Action::TypeText {
            application,
            selector,
            text,
            sensitive,
        } => {
            bounded(application)
                && application.len() <= 256
                && !application.starts_with("browser:")
                && !sensitive
                && !text.trim().is_empty()
                && text.len() <= crate::plan_bindings::MAX_INSERT_BYTES
                && !text.contains('\0')
                && selector.as_ref().is_none_or(|selector| {
                    matches!(selector.role.as_deref(), Some("text_field" | "text_area"))
                        && selector.label.as_deref().is_some_and(|label| {
                            !label.trim().is_empty()
                                && label.len() <= 160
                                && !label.chars().any(char::is_control)
                        })
                        && selector.automation_id.is_none()
                        && selector.browser_selector.is_none()
                })
        }
        Action::SetApplicationControl {
            application,
            system_id,
            system_fingerprint,
            capability_id,
            control_id,
            value,
        } => {
            bounded(application)
                && !system_id.is_nil()
                && valid_lower_hex_digest(system_fingerprint)
                && !capability_id.is_empty()
                && capability_id.len() <= 128
                && capability_id.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'.' | b'_' | b'-' | b':')
                })
                && valid_lower_hex_digest(control_id)
                && value.validate().is_ok()
        }
        Action::ActivateApplicationControl {
            application,
            selector,
            expected_selector,
            ..
        } => {
            application.len() <= 256
                && bounded(application)
                && !application.starts_with("browser:")
                && browser_semantic_selector(
                    selector,
                    &["button", "menu_item", "menu_button", "popup_button", "tab"],
                )
                && browser_semantic_selector(
                    expected_selector,
                    &[
                        "button",
                        "menu_item",
                        "menu_button",
                        "popup_button",
                        "tab",
                        "dialog",
                        "sheet",
                        "window",
                        "group",
                        "static_text",
                        "text_field",
                        "text_area",
                        "checkbox",
                        "radio_button",
                        "slider",
                        "switch",
                    ],
                )
        }
        Action::SetApplicationToggle {
            application,
            selector,
            ..
        } => {
            bounded(application)
                && application.len() <= 256
                && !application.starts_with("browser:")
                && browser_semantic_selector(selector, &["checkbox", "switch"])
        }
        Action::SetBrowserControl { selector, value } => {
            let role = selector.role.as_deref().unwrap_or("").to_ascii_lowercase();
            matches!(role.as_str(), "checkbox" | "switch" | "radio")
                && selector.label.as_deref().is_some_and(|label| {
                    !label.trim().is_empty()
                        && label.len() <= 160
                        && !label.chars().any(char::is_control)
                })
                && selector.automation_id.is_none()
                && selector.browser_selector.is_none()
                && (role != "radio" || *value)
        }
        Action::FillBrowserField { selector, text } => {
            let role = selector.role.as_deref().unwrap_or("").to_ascii_lowercase();
            matches!(role.as_str(), "textbox" | "searchbox" | "combobox")
                && selector.label.as_deref().is_some_and(|label| {
                    !label.trim().is_empty()
                        && label.len() <= 160
                        && !label.chars().any(char::is_control)
                })
                && selector.automation_id.is_none()
                && selector.browser_selector.is_none()
                && text.len() <= 4096
                && !text.contains('\0')
        }
        Action::SelectBrowserOption {
            selector,
            option_label,
        } => {
            selector.role.as_deref() == Some("combobox")
                && selector.label.as_deref().is_some_and(|label| {
                    !label.trim().is_empty()
                        && label.len() <= 160
                        && !label.chars().any(char::is_control)
                })
                && selector.automation_id.is_none()
                && selector.browser_selector.is_none()
                && !option_label.trim().is_empty()
                && option_label.len() <= 160
                && option_label.as_str()
                    == option_label
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                && !option_label.chars().any(char::is_control)
        }
        Action::FollowBrowserLink { selector } => {
            selector.role.as_deref() == Some("link")
                && selector.label.as_deref().is_some_and(|label| {
                    !label.trim().is_empty()
                        && label.len() <= 160
                        && !label.chars().any(char::is_control)
                })
                && selector.automation_id.is_none()
                && selector.browser_selector.is_none()
        }
        Action::ActivateBrowserControl {
            selector,
            expected_selector,
            ..
        } => {
            browser_semantic_selector(selector, &["button", "tab", "menuitem"])
                && browser_semantic_selector(
                    expected_selector,
                    &[
                        "button",
                        "tab",
                        "menuitem",
                        "dialog",
                        "alert",
                        "status",
                        "heading",
                        "region",
                        "listbox",
                        "combobox",
                        "checkbox",
                        "switch",
                        "radio",
                        "link",
                        "textbox",
                        "searchbox",
                        "slider",
                        "tooltip",
                    ],
                )
        }
        Action::ScrollBrowserPage { direction, pixels } => {
            matches!(
                direction,
                BrowserScrollDirection::Up | BrowserScrollDirection::Down
            ) && (100..=1_000).contains(pixels)
        }
        Action::BrowserTabControl { operation } => matches!(
            operation,
            BrowserTabOperation::ZoomIn
                | BrowserTabOperation::ResetZoom
                | BrowserTabOperation::Mute
                | BrowserTabOperation::Unmute
                | BrowserTabOperation::EnterFullscreen
                | BrowserTabOperation::ExitFullscreen
                | BrowserTabOperation::ScrollToTop
                | BrowserTabOperation::Reload
                | BrowserTabOperation::GoBack
                | BrowserTabOperation::GoForward
                | BrowserTabOperation::CloseTab
                | BrowserTabOperation::PreviousTab
                | BrowserTabOperation::NextTab
                | BrowserTabOperation::BookmarkPage
                | BrowserTabOperation::ReopenLastClosedTab
        ),
        Action::NavigateUrl { url, new_tab } => bounded(url) && !new_tab,
        Action::AskUser { question } => bounded(question),
        _ => false,
    };
    if !valid {
        return Err(CoreError::InvalidAction(
            "Action does not satisfy an enabled feature schema".into(),
        ));
    }
    Ok(())
}

pub fn is_enabled(kind: &str) -> bool {
    registry()
        .iter()
        .any(|manifest| manifest.enabled && manifest.id == kind)
}

pub(crate) fn is_read_only_data(action: &crate::domain::Action) -> bool {
    if let crate::domain::Action::OrganizeFolder { organization } = action {
        return organization.preview && is_enabled(action.kind());
    }
    registry()
        .iter()
        .find(|manifest| manifest.enabled && manifest.id == action.kind())
        .is_some_and(|manifest| {
            !manifest.effects.is_empty() && manifest.effects.iter().all(|effect| effect == "read")
        })
}

pub fn validate_enabled(action: &crate::domain::Action) -> CoreResult<()> {
    validate(action)?;
    if !is_enabled(action.kind()) {
        return Err(CoreError::ExecutorUnavailable(
            "This operation has no enabled feature contract".into(),
        ));
    }
    Ok(())
}

fn max_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.contains('\0')
}

fn browser_semantic_selector(selector: &crate::domain::ElementSelector, roles: &[&str]) -> bool {
    selector
        .role
        .as_deref()
        .is_some_and(|role| roles.contains(&role))
        && selector.label.as_deref().is_some_and(|label| {
            !label.trim().is_empty()
                && label.len() <= 160
                && label == label.split_whitespace().collect::<Vec<_>>().join(" ")
                && !label.chars().any(char::is_control)
        })
        && selector.automation_id.is_none()
        && selector.browser_selector.is_none()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureManifest {
    pub id: String,
    pub version: u32,
    pub input_schema: Value,
    pub executor: String,
    pub effects: Vec<String>,
    pub verifier: String,
    pub max_duration_ms: u64,
    pub enabled: bool,
    pub supported_platforms: Vec<String>,
}

pub fn manifests() -> Vec<FeatureManifest> {
    registry().to_vec()
}

fn registry() -> &'static [FeatureManifest] {
    static REGISTRY: OnceLock<Vec<FeatureManifest>> = OnceLock::new();
    REGISTRY.get_or_init(build_manifests)
}

fn build_manifests() -> Vec<FeatureManifest> {
    let string = || json!({"type":"string","minLength":1,"maxLength":4096});
    let schema = |properties: Value, required: Vec<&str>| json!({"type":"object","additionalProperties":false,"properties":properties,"required":required});
    let semantic_selector = |roles: &[&str]| json!({"type":"object","additionalProperties":false,"properties":{"role":{"type":"string","enum":roles},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]});
    [
        ("search_memories","native",vec!["read"],"review a bounded query over current-chat and explicitly global memories; encrypted storage, query/scope/revision-bound pagination and independent readback; never reads other chats or grants authority",crate::memory_control::search_schema()),
        ("remember_memory","native",vec!["read","modify"],"review exact subject, content, kind and scope and save a new untrusted memory sourced to the actual user message; rejects credentials and disabled memory; independent durable readback; no implicit replacement",crate::memory_control::remember_schema()),
        ("update_memory","native",vec!["read","modify"],"review and atomically correct one saved fact using its current digest, preserving kind, scope and enabled state; revoke the old context and derived memories in the same transaction; ends this management run",crate::memory_control::update_schema()),
        ("forget_memory","native",vec!["read","modify"],"review one exact current memory with its digest; atomically reject stale records, remove derived memories and retire their context; ends management run without another model call; historical messages remain inspectable but excluded",crate::memory_control::forget_schema()),
        ("create_schedule","native",vec!["read","create"],"review exact future instructions, time or file trigger, read/create folders, expiry and run budget; atomically create a new schedule and its conversation, then independently verify its stored definition before the scheduler can fire",crate::schedule_control::input_schema()),
        ("inspect_device_preferences","native",vec!["read"],"read per-user saved device names, types, routes, defaults, revision and digest; independently verify encrypted storage; names create no pairing, transfer or remote-control authority",schema(json!({}),vec![])),
        ("save_device_preference","native",vec!["read","modify"],"review and save a user-supplied device preference using current revision and digest; companion fingerprints must already be paired; transactional stale-state rejection and independent readback; never sends content",crate::device_control::save_schema()),
        ("forget_device_preference","native",vec!["read","modify"],"review and remove an exact saved device preference using current revision and digest; independent readback; retains pairing, connections and received files",crate::device_control::forget_schema()),
        ("share_with_companion","native",vec!["read","release_data"],"share one reviewed file or HTTPS link with the exact live paired device selected through the saved directory and verify the authenticated receiver's storage receipt",crate::companion_share::input_schema()),
        ("share_with_device","native",vec!["read","release_data"],"review one exact file or link and use the selected route; pair with a live companion or let the user select in the system AirDrop picker; AirDrop verifies the OS report without asserting receiver storage",crate::companion_share::device_input_schema(false, None)),
        ("inspect_model_connections","native",vec!["read"],"read bounded metadata for saved model connections and current selection; independently confirm durable settings; no keys, endpoint requests, downloads or readiness claims",schema(json!({}),vec![])),
        ("select_model_connection","native",vec!["read","modify"],"select a saved local model package, existing connection, startup provider or disabled mode using exact settings revision and digest; approve the actual endpoint, atomically persist selection and verify durable readback; ends this management request and does not test inference",schema(json!({"selection":{"anyOf":[{"type":"object","additionalProperties":false,"properties":{"kind":{"type":"string","enum":["startup","disabled","native_package"]}},"required":["kind"]},{"type":"object","additionalProperties":false,"properties":{"kind":{"type":"string","const":"connection"},"id":{"type":"string","format":"uuid"}},"required":["kind","id"]}]},"expected_revision":{"type":"integer","minimum":0,"maximum":i64::MAX-1},"expected_digest":{"type":"string","pattern":"^[0-9a-f]{64}$"}}),vec!["selection","expected_revision","expected_digest"])),
        ("search_conversations","native",vec!["read"],"reviewed title lookup with optional indexed message-word matching across retained chats; excludes retired context from message matching, returns metadata only and independently compares each bounded page with fresh storage",schema(json!({"query":{"type":"string","maxLength":256},"include_messages":{"type":"boolean","description":"Matching scope is independent of returned fields. Use true to find discussions by topic or message words, even when the requested output is chat titles. Use false only to match titles themselves. True searches title fragments and all query words in one eligible message; it already includes title matches, so do not also issue a title-only search for the same query. Retired messages are excluded. Neither scope returns message text."},"archived":{"type":["boolean","null"]},"max_results":{"type":"integer","minimum":1,"maximum":10},"cursor":{"type":["string","null"],"minLength":1,"maxLength":256,"description":"Use null for the first page. For another page, copy the returned next_cursor exactly with the same query, archived filter and include_messages value. Never use an empty string."}}),vec!["query","include_messages","archived","max_results","cursor"])),
        ("open_conversation","native",vec!["control_application"],"open one exact retained conversation in the authenticated Sage UI; preserve drafts, bind native view and session, independently verify loaded visible history without returning messages to the model",schema(json!({"id":{"type":"string","format":"uuid"},"expected_digest":{"type":"string","pattern":"^[0-9a-f]{64}$"}}),vec!["id","expected_digest"])),
        ("update_conversation","native",vec!["read","modify"],"change only requested title, pin or archive flags on an exact conversation and expected metadata digest from search_conversations; exact review, transactional stale-state rejection and fresh storage readback; unfinished conversations cannot be archived",schema(json!({"id":{"type":"string","format":"uuid"},"expected_digest":{"type":"string","pattern":"^[0-9a-f]{64}$"},"title":{"type":["string","null"],"minLength":1,"maxLength":512},"pinned":{"type":["boolean","null"]},"archived":{"type":["boolean","null"]}}),vec!["id","expected_digest","title","pinned","archived"])),
        ("control_application_window","native",vec!["read","control_application"],"set the minimized state of one retained standard AX window in a signed process after exact approval; independently verify the same window and final state; no activation, keys or menu invocation",schema(json!({"application":{"type":["string","null"],"minLength":1,"maxLength":256},"operation":{"type":"string","enum":["minimize","restore"]},"window_title":{"type":["string","null"],"minLength":1,"maxLength":512}}),vec!["application","operation","window_title"])),
        ("change_setting","native",vec!["read","modify"],"bind the default output device, topology and prior levels; change output volume in percent, volume_delta in percentage points, or mute as 0/1 after exact approval; independently verify the same device and final values",schema(json!({"namespace":{"type":"string","enum":[crate::system_audio::NAMESPACE]},"key":{"type":"string","enum":["volume","volume_delta","mute"]},"value":{"type":"number","minimum":-100,"maximum":100}}),vec!["namespace","key","value"])),
        ("edit_application","native",vec!["read","control_application","external_commitment"],"invoke one standard editing menu operation in the signed foreground app, bound to the exact focused field or current file document, then independently verify clipboard, selection, text or saved state",schema(json!({"application":{"type":["string","null"],"minLength":1,"maxLength":256},"operation":{"type":"string","enum":crate::application_edit::EditingOperation::ALL}}),vec!["application","operation"])),
        ("fetch_public","native",vec!["read","network"],"TLS response URL, status and content digest",schema(json!({"url":string(),"max_bytes":{"type":"integer","minimum":1,"maximum":1048576}}),vec!["url","max_bytes"])),
        (crate::public_research::TOOL,"native",vec!["read","network","release_data"],"verify bounded web excerpts against the approved query or exact source URLs and cite selected passages",schema(json!({
            "query":{"type":"string","minLength":1,"maxLength":crate::public_research::MAX_QUERY,"description":"An exact part of the current request to research. Use no other context."},
            "sources":{"type":"array","minItems":0,"maxItems":crate::public_research::MAX_DIRECT_SOURCES,"items":{"type":"string","maxLength":2048},"description":"All explicit HTTPS source URLs in the request, in order. Use an empty list for public search."}
        }),vec!["query","sources"])),
        ("inspect_browser_page","browser",vec!["read"],"read the active paired page's title, URL, bounded visible text and labeled controls after exact approval; no clicks, typing, navigation or new pairing; independently recheck its exact document identity",schema(json!({}),vec![])),
        (crate::browser_form::INSPECT,"browser",vec!["read"],"recheck the exact form and return visible labels, choices and blank state",schema(json!({}),vec![])),
        (crate::browser_form::FILL,"browser",vec!["network","control_browser","external_commitment"],"fill only the approved blank fields and verify each value and preservation of other supported fields",schema(json!({
            "answers":{"type":"array","minItems":1,"maxItems":crate::browser_form::MAX_ANSWERS,"items":{
                "type":"object","additionalProperties":false,"required":["field_id","value"],"properties":{
                    "field_id":{"type":"integer","minimum":1,"maximum":24,"description":"Field id from the latest verified form in this task."},
                    "value":{"type":"string","minLength":1,"maxLength":2048,"description":"Exact user-provided text or choice label."}
                }}}
        }),vec!["answers"])),
        ("search_browser_page","browser",vec!["network","control_browser","external_commitment"],"resolve a uniquely labeled GET search form on the active paired page; approve its exact same-origin query URL, navigate once, and verify the resulting document; no hidden form values are serialized; inspect the result before describing its contents",schema(json!({"selector":semantic_selector(&["textbox","searchbox","combobox"]),"query":string()}),vec!["selector","query"])),
        ("find_browser_text","browser",vec!["read","control_browser"],"find a bounded text query in the visible rendered content of the active paired page, select and scroll to the match, then verify the result without returning surrounding page text",schema(json!({"query":{"type":"string","minLength":1,"maxLength":128}}),vec!["query"])),
        ("browser_tab_control","browser",vec!["control_browser"],"perform one typed control on the prepared active paired Chrome tab or window and independently verify the corresponding tab, navigation, window, bookmark, or restored-session state",schema(json!({"operation":{"type":"string","enum":BrowserTabOperation::ALL}}),vec!["operation"])),
        ("read_file","native",vec!["read"],"bounded regular-file read",schema(json!({"path":string(),"max_bytes":{"type":"integer","minimum":1,"maximum":16777216}}),vec!["path","max_bytes"])),
        ("read_image_text","native",vec!["read"],"recognize text in a reviewed static image using a signed local helper and independently check the unchanged source bytes; returns verified full text",schema(json!({"path":crate::plan_bindings::path_schema()}),vec!["path"])),
        ("read_documents","native",vec!["read"],"expand exact local documents into separately authorized independent reads and collect located evidence from each",schema(json!({"sources":crate::document_set::sources_schema()}),vec!["sources"])),
        (crate::session_restore::TOOL,"native",vec!["read","control_application","release_data"],"restore locally recorded applications, documents, folders and browser tabs for a calendar day through freshly authorized and independently verified opens",schema(json!({"session":crate::session_restore::SessionRequest::schema()}),vec!["session"])),
        (crate::workspace_capture::TOOL,"native",vec!["read","create"],"verify and save a reviewed current application or paired Chrome window for later local restoration",schema(json!({"capture":crate::workspace_capture::Request::schema()}),vec!["capture"])),
        (crate::file_activity::TOOL,"native",vec!["read"],"read independently verified file changes in the stated time window from the encrypted journal; display paths only in the local activity panel",schema(json!({"activity":crate::file_activity::Query::schema()}),vec!["activity"])),
        (crate::stored_data::TOOL,"native",vec!["read"],"show categories and counts of records retained by Sage on this Mac, with local management controls",schema(json!({}),vec![])),
        (crate::sage_preferences::TOOL,"native",vec!["modify"],"turn off one explicitly requested Sage feature: cloud inference or wake-word listening",schema(json!({"feature":{"type":"string","enum":["cloud_models","wake_word_listening"]}}),vec!["feature"])),
        ("organize_folder","native",vec!["read","create","modify"],"group one folder by extension or topic, or find a dated Chrome download by topic and review its exact rename",schema(json!({"organization":crate::folder_organization::schema()}),vec!["organization"])),
        ("list_directory","native",vec!["read"],"fresh directory identity and exact bounded page; continue with next_cursor until null",schema(json!({"path":string(),"page_size":{"type":"integer","minimum":1,"maximum":64},"cursor":{"type":["string","null"],"minLength":1,"maxLength":4096,"description":"Use null for the first page. For another page, copy the returned next_cursor exactly. Never use an empty string."}}),vec!["path","page_size","cursor"])),
        ("search_files","native",vec!["read"],"bounded recursive search of filenames, file metadata, UTF-8 text, and supported PDF/Office documents inside one authorized folder; returns redacted paths, excerpts, document locations, optional normalized PDF OCR regions, and completeness in an 8 KiB report",crate::execution::search::input_schema(None)),
        ("write_file","native",vec!["create","modify"],"exact target content hash",schema(json!({"path":string(),"content":crate::plan_bindings::content_schema(),"overwrite":{"type":"boolean"}}),vec!["path","content","overwrite"])),
        ("copy_file","native",vec!["read","create"],"new destination contains the exact prepared source bytes",schema(json!({"source":string(),"destination":string()}),vec!["source","destination"])),
        ("compare_files","native",vec!["read"],"fresh comparison of exact prepared file identities and content hashes",schema(json!({"first":string(),"second":string()}),vec!["first","second"])),
        ("move_file","native",vec!["read","create","delete"],"atomic no-clobber move of the approved regular file identity; source absence and destination identity are independently verified",schema(json!({"source":string(),"destination":string()}),vec!["source","destination"])),
        ("delete_file","native",vec!["delete"],"file absence with an identity- and content-bound private undo copy",schema(json!({"path":string()}),vec!["path"])),
        ("create_folder","native",vec!["create"],"directory identity",schema(json!({"path":string()}),vec!["path"])),
        ("open_application","native",vec!["control_application"],"application identity and running state",schema(json!({"application":string()}),vec!["application"])),
        ("close_application","native",vec!["control_application"],"request a normal quit of one exact signed running process after approval; never force quit, dismiss save prompts, close one document or terminate a replacement process; independently verify the app has exited",schema(json!({"application":string()}),vec!["application"])),
        ("open_user_folder","native",vec!["control_application"],"open one OS-defined standard folder in signed Finder and independently observe its visible window location using Accessibility; no folder contents are read",schema(json!({"application":{"type":"string","const":"com.apple.finder"},"folder":{"type":"string","enum":["applications","desktop","documents","downloads","movies","music","pictures","public","trash"]}}),vec!["application","folder"])),
        ("open_local_item","native",vec!["control_application","release_data"],"review an exact local document or folder and its signed handler; independently verify the exact focused window path in the same process",schema(json!({"path":crate::plan_bindings::path_schema(),"application":{"type":["string","null"],"minLength":1,"maxLength":256,"description":"Use null for the registered default handler, or the installed app expressly requested by the user."}}),vec!["path","application"])),
        (crate::document_image::TOOL,"native",vec!["read","modify","control_application","release_data"],"verify the exact imported image in the reviewed document of the same signed process",schema(json!({"application":{"type":"string","minLength":1,"maxLength":256}}),vec!["application"])),
        (crate::editor_line_wrap::TOOL,"native",vec!["modify","control_application"],"verify the checked menu state and independently measure line layout in the same active editor",schema(json!({"application":{"type":"string","minLength":1,"maxLength":256},"enabled":{"type":"boolean"}}),vec!["application","enabled"])),
        ("show_pdf_match","native",vec!["read","control_application"],"verify the requested text selection on the current page of the reviewed PDF in Sage's viewer",crate::pdf_navigation::schema(None)),
        (crate::editor_watch::TOOL,"native",vec!["read"],"recheck the approved editor and unchanged visible text before showing revision-bound suggestions in Sage",schema(json!({
            "seconds":{"type":"integer","minimum":crate::editor_watch::MIN_SECONDS,"maximum":crate::editor_watch::MAX_SECONDS,"default":crate::editor_watch::default_seconds()},
            "focus":{"type":["string","null"],"minLength":1,"maxLength":160,"description":"Optional review focus requested by the user."}
        }),vec!["seconds","focus"])),
        ("compose_image_pdf","native",vec!["read","create"],"verify by rendering each page against the corresponding ordered source image before exclusive publication",schema(json!({
            "images":{"type":"array","minItems":1,"maxItems":crate::document_worker_process::pdf_assembly::MAX_IMAGES,"items":{"type":"string","minLength":2,"maxLength":4096},"description":"Exact absolute source image paths in the requested page order. Preserve repeated images when the user asks for them."},
            "destination":{"type":"string","minLength":2,"maxLength":4096,"description":"Unused absolute destination ending in .pdf."}
        }),vec!["images","destination"])),
        (crate::pdf_assembly::MERGE_TOOL,"native",vec!["read","create"],"verify every page of the saved PDF against the ordered original PDFs",schema(json!({
            "documents":{"type":"array","minItems":sage_protocol::pdf_merge::MIN_DOCUMENTS,"maxItems":sage_protocol::pdf_merge::MAX_DOCUMENTS,"items":{"type":"string","minLength":2,"maxLength":4096},"description":"Exact absolute PDF paths in the requested order."},
            "destination":{"type":"string","minLength":2,"maxLength":4096,"description":"Unused absolute PDF destination."}
        }),vec!["documents","destination"])),
        ("export_pdf_tables","native",vec!["read","create"],"verify detected PDF table cells and provenance in a workbook before publishing to a new local path",schema(json!({
            "source":{"type":["string","null"],"minLength":2,"maxLength":4096,"description":"Exact absolute PDF path, or null when the user explicitly refers to the current or selected PDF."},
            "destination":{"type":["string","null"],"minLength":2,"maxLength":4096,"description":"Exact unused absolute .xlsx path, or null to propose a workbook next to the PDF."}
        }),vec!["source","destination"])),
        ("inspect_application","native",vec!["read"],"read a bounded snapshot of the named foreground application's visible controls after exact approval; no typing, activation or screenshots; verify the signed process independently; labels remain untrusted data",schema(json!({"application":string()}),vec!["application"])),
        (crate::document_review::TOOL,"native",vec!["read","create"],"read the reviewed document collection, group matching source evidence and check the saved Markdown report",schema(json!({"review":crate::document_review::schema()}),vec!["review"])),
        (crate::application_capabilities::TOOL,"native",vec!["read"],"recheck matching installed declarations and previously verified controls against the signed installed apps",schema(json!({
            "operations":{"type":"array","minItems":1,"maxItems":4,"items":{"type":"string","minLength":2,"maxLength":32},"description":"Alternative ordinary words for the requested operation, one word per item. A match needs one of these words."},
            "subjects":{"type":"array","maxItems":3,"items":{"type":"string","minLength":2,"maxLength":32},"description":"Include the named object or file format. Only leave empty if the request mentions no object or format."},
            "application":{"type":["string","null"],"maxLength":256,"description":"Exact app name or bundle ID if the user names one, otherwise null."}
        }),vec!["operations","subjects","application"])),
        ("activate_application_control","native",vec!["external_commitment","control_application"],"activates one exact-label native accessibility control in the prepared signed foreground application and window, after exact approval; independently verifies the requested visibility transition in that same running application; UI visibility does not verify external commitments",schema(json!({"application":{"type":"string","minLength":1,"maxLength":256},"selector":semantic_selector(&["button","menu_item","menu_button","popup_button","tab"]),"expected_selector":semantic_selector(&["button","menu_item","menu_button","popup_button","tab","dialog","sheet","window","group","static_text","text_field","text_area","checkbox","radio_button","slider","switch"]),"expected_visible":{"type":"boolean"}}),vec!["application","selector","expected_selector","expected_visible"])),
        ("type_text","native",vec!["external_commitment","control_application"],"exact approved text or text from a verified prerequisite inserted into the current accessible field and checked by a fresh value digest",schema(json!({"application":{"type":"string","minLength":1,"maxLength":256},"selector":{"type":["object","null"],"additionalProperties":false,"properties":{"role":{"type":"string","enum":["text_field","text_area"]},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]},"text":crate::plan_bindings::insertion_schema(),"sensitive":{"type":"boolean","enum":[false]}}),vec!["application","selector","text","sensitive"])),
        ("set_application_control","native",vec!["control_application"],"fresh independent accessibility value readback for the exact signed foreground application and learned control",schema(json!({"application":string(),"system_id":{"type":"string","format":"uuid"},"system_fingerprint":{"type":"string","pattern":"^[0-9a-f]{64}$"},"capability_id":{"type":"string","minLength":1,"maxLength":128},"control_id":{"type":"string","pattern":"^[0-9a-f]{64}$"},"value":{"type":["boolean","number"]}}),vec!["application","system_id","system_fingerprint","capability_id","control_id","value"])),
        ("set_application_toggle","native",vec!["external_commitment","control_application"],"sets one exact-label native checkbox or switch after exact approval, by one press of the prepared accessibility object; independently verifies its Boolean value in the same signed process and focused window; application handler effects beyond the control remain unverified",schema(json!({"application":{"type":"string","minLength":1,"maxLength":256},"selector":semantic_selector(&["checkbox","switch"]),"value":{"type":"boolean"}}),vec!["application","selector","value"])),
        ("set_browser_control","browser",vec!["network","control_browser"],"sets one exact-label checkbox, switch, or radio through the current paired page handler; Core binds the exact origin and document, site effects may occur, and a fresh value readback is required",schema(json!({"selector":{"type":"object","additionalProperties":false,"properties":{"role":{"type":"string","enum":["checkbox","switch","radio"]},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]},"value":{"type":"boolean"}}),vec!["selector","value"])),
        ("fill_browser_field","browser",vec!["network","control_browser"],"fills one exact-label visible non-sensitive text field on the current paired page; Core binds the origin and document, page handlers may run, and an independent readback checks the value digest",schema(json!({"selector":{"type":"object","additionalProperties":false,"properties":{"role":{"type":"string","enum":["textbox","searchbox","combobox"]},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]},"text":{"type":"string","maxLength":4096}}),vec!["selector","text"])),
        ("select_browser_option","browser",vec!["network","control_browser"],"selects one exact visible option in a uniquely labeled native dropdown on the current paired page; Core binds the origin and document, page handlers may run, and an independent readback checks the selected option digest",schema(json!({"selector":{"type":"object","additionalProperties":false,"properties":{"role":{"type":"string","enum":["combobox"]},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]},"option_label":{"type":"string","minLength":1,"maxLength":160}}),vec!["selector","option_label"])),
        ("follow_browser_link","browser",vec!["external_commitment"],"follows one exact-label visible same-origin link after resolving and previewing its destination during preparation; the click is verified against the resulting URL",schema(json!({"selector":{"type":"object","additionalProperties":false,"properties":{"role":{"type":"string","enum":["link"]},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]}}),vec!["selector"])),
        ("activate_browser_control","browser",vec!["external_commitment","control_browser","network"],"activates one exact-label button, tab or menu item bound to the prepared DOM element; requires the specified element to change visibility in the same paired document and independently verifies that UI change; website commitments are not verified by visibility",schema(json!({"selector":semantic_selector(&["button","tab","menuitem"]),"expected_selector":semantic_selector(&["button","tab","menuitem","dialog","alert","status","heading","region","listbox","combobox","checkbox","switch","radio","link","textbox","searchbox","slider","tooltip"]),"expected_visible":{"type":"boolean"}}),vec!["selector","expected_selector","expected_visible"])),
        ("scroll_browser_page","browser",vec!["network","control_browser"],"scrolls the active paired page by a bounded amount and verifies the exact same document moved in the requested direction",schema(json!({"direction":{"type":"string","enum":["up","down"]},"pixels":{"type":"integer","minimum":100,"maximum":1000}}),vec!["direction","pixels"])),
        ("navigate_url","browser",vec!["external_commitment"],"paired document and exact URL",schema(json!({"url":string(),"new_tab":{"type":"boolean","enum":[false]}}),vec!["url","new_tab"])),
        ("open_browser_tab","browser",vec!["release_data","external_commitment"],"open one exact public HTTPS URL or one fixed local Chrome page through the Sage Chrome companion; set new_window=true only when a separate new Chrome window is requested, otherwise open a new tab; verify the created tab/window identity and address without reading existing pages",schema(json!({"application":{"type":"string","const":"com.google.Chrome"},"url":{"type":"string","maxLength":4096},"new_window":{"type":"boolean"}}),vec!["application","url","new_window"])),
        ("watch_browser_download","browser",vec!["read"],"repeat read-only checks of the exact reviewed Chrome record and independently check its completed destination on disk",schema(json!({
            "selector":{"anyOf":[
                {"type":"object","additionalProperties":false,"properties":{"kind":{"type":"string","const":"active"}},"required":["kind"]},
                {"type":"object","additionalProperties":false,"properties":{"kind":{"type":"string","const":"latest_completed"}},"required":["kind"]},
                {"type":"object","additionalProperties":false,"properties":{"kind":{"type":"string","const":"latest_matching"},"extensions":{"type":"array","minItems":1,"maxItems":crate::browser_download::MAX_EXTENSIONS,"items":{"type":"string","minLength":1,"maxLength":16,"pattern":"^[a-z0-9]+$"}}},"required":["kind","extensions"]},
                {"type":"object","additionalProperties":false,"properties":{"kind":{"type":"string","const":"file_name"},"name":{"type":"string","minLength":1,"maxLength":255}},"required":["kind","name"]}
            ],"description":"Choose an active download, the most recent completion, the most recent completion with one of the given file extensions, or an exact filename. Give lowercase extensions without a dot."},
            "wait_seconds":{"type":"integer","minimum":1,"maximum":120,"description":"Maximum time to wait for this download. Use 120 when the user does not specify a limit."}
        }),vec!["selector","wait_seconds"])),
        ("ask_user","user_interaction",vec![],"authenticated user reply",schema(json!({"question":string()}),vec!["question"])),
    ].into_iter().map(|(id,executor,effects,verifier,input_schema)|FeatureManifest {
        id:id.into(),version:if matches!(id,"search_conversations"|"share_with_companion") {3} else {2},input_schema,executor:executor.into(),effects:effects.into_iter().map(String::from).collect(),
        verifier:verifier.into(),max_duration_ms:match id {
            "change_setting" | "control_application_window" => 500,
            "share_with_companion" | "share_with_device" => 390_000,
            "watch_browser_download" => 140_000,
            "compose_image_pdf" | crate::pdf_assembly::MERGE_TOOL => 55_000,
            "export_pdf_tables" => 215_000,
            crate::document_review::TOOL => 305_000,
            crate::editor_watch::TOOL => 250_000,
            _ => 30_000,
        },
        enabled: (!matches!(id, "set_application_control" | "type_text" | "activate_application_control" | "set_application_toggle" | "edit_application" | "change_setting" | "control_application_window") || cfg!(target_os = "macos"))
            && (!matches!(id, "read_image_text" | crate::browser_form::INSPECT | crate::browser_form::FILL | crate::application_capabilities::TOOL | crate::document_review::TOOL | crate::document_image::TOOL | crate::editor_line_wrap::TOOL | crate::session_restore::TOOL | crate::workspace_capture::TOOL) || cfg!(target_os = "macos"))
            && (!matches!(id, "open_application" | "close_application" | "open_user_folder" | "open_local_item" | "show_pdf_match" | "compose_image_pdf" | crate::pdf_assembly::MERGE_TOOL | "export_pdf_tables" | "open_browser_tab" | "watch_browser_download" | "inspect_application" | "share_with_companion" | "share_with_device" | crate::editor_watch::TOOL) || cfg!(target_os = "macos"))
            && (id != "move_file" || cfg!(target_os = "macos")),
        supported_platforms: vec!["macos".into()],
    }).collect()
}
pub(crate) fn valid_lower_hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn descriptors() -> Vec<ToolDescriptor> {
    registry()
        .iter()
        .filter(|m| m.enabled)
        .map(|m| ToolDescriptor {
            description: tool_description(&m.id).into(),
            name: m.id.clone(),
            version: m.version.to_string(),
            input_schema: m.input_schema.clone(),
            output_schema: json!({"type":"object","required":["verdict","summary","output"]}),
            risk: "broker-classified".into(),
            required_capabilities: m.effects.clone(),
            supported_platforms: m.supported_platforms.clone(),
            requires_confirmation: true,
            executor: m.executor.clone(),
            timeout_ms: m.max_duration_ms,
            verification_strategy: m.verifier.clone(),
        })
        .collect()
}

fn tool_description(id: &str) -> &'static str {
    match id {
        "search_memories" => {
            "Search saved facts and personal preferences in current-chat and global memory. Empty query lists records. Returns record IDs and digests."
        }
        "remember_memory" => {
            "Save one reviewed fact or preference in this chat or global scope. New record only; no credentials or authority. Search before correcting information."
        }
        "update_memory" => {
            "Correct a saved fact or preference using its ID and digest from relevant_memories or search_memories. Preserves kind/scope; ends this run."
        }
        "forget_memory" => {
            "Forget a saved fact or preference using its ID and digest from relevant_memories or search_memories. Revokes derived context; ends this run."
        }
        "inspect_device_preferences" => {
            "Read saved device IDs, names, types, sharing routes, defaults, revision and digest. Does not connect, pair or transfer content."
        }
        "save_device_preference" => {
            "Save/update a named device's sharing name, route and default. Use inspect_device_preferences for revision/digest; null ID creates a record. No transfer."
        }
        "forget_device_preference" => {
            "Remove an iPhone, Mac or other device's sharing/default record. Use inspect_device_preferences for ID/revision/digest. Keeps pairing and received files."
        }
        "share_with_companion" => {
            "Review and send a file, link or current item to the saved default or exact saved device ID via a live companion. Files require a selected read folder."
        }
        "share_with_device" => {
            "Share a file, HTTPS link or current item with an iPhone, iPad or Mac using its saved route, AirDrop or Sage Companion."
        }
        "create_schedule" => {
            "Save future instructions for a time or file condition with read/create scopes, expiry and run limit. Do not execute or search for future inputs now."
        }
        "inspect_model_connections" => {
            "Read saved model connection IDs, names, model IDs, endpoints, selection, revision and digest. Credentials and inference readiness are excluded."
        }
        "select_model_connection" => {
            "Select an existing connection, startup provider or disabled mode with current revision/digest. Applies to future requests; does not test inference."
        }
        "search_conversations" => {
            "Search titles and message words with include_messages=true; false searches titles only. Both return conversation metadata only. Continue incomplete pages."
        }
        "open_conversation" => {
            "Open the exact chat in Sage using its ID and metadata digest from search_conversations. History is shown only in the native UI, not returned here."
        }
        "update_conversation" => {
            "Rename, pin/unpin or archive/restore an exact conversation using its current digest. Null fields preserve values; unfinished work blocks archiving."
        }
        "control_application_window" => {
            "Minimize or restore one exact standard window in the current or named Mac app."
        }
        "change_setting" => {
            "Change default output audio: volume 0–100%, volume_delta in percentage points, or mute 0/1."
        }
        "edit_application" => {
            "Copy, paste, select all, undo, redo, or save in the current or named foreground Mac app."
        }
        "fetch_public" => "Fetch bounded content from a public HTTPS URL.",
        crate::public_research::TOOL => "Research a standalone public question and cite the evidence. Use exact HTTPS sources explicitly supplied in the request or search the public web.",
        "inspect_browser_page" => {
            "Read the active paired page's title, URL, visible text, and labeled controls."
        }
        crate::browser_form::INSPECT => "Find remaining blank fields and choices in a partially completed application or form in the paired browser.",
        crate::browser_form::FILL => "Finish blank fields in a partly completed web form or application using provided answers. Preserve completed fields and ask for final review.",
        "search_browser_page" => {
            "Search a visible field on the active paired page using its GET search form."
        }
        "find_browser_text" => "Find text in the visible content of the active paired page.",
        "browser_tab_control" => {
            "Control the active paired Chrome tab or window and verify its resulting state."
        }
        "read_file" => "Read bounded text or supported document content from one authorized file.",
        "read_image_text" => "Read or extract text from an exact local image or screenshot with on-device OCR. It produces a verified result for other tools.",
        "read_documents" => "Read an exact set of documents for one comparison or synthesis. Use it as the only call in the turn.",
        crate::session_restore::TOOL => "Reopen a previous working session from verified activity on one date or from the latest saved session for a named project. Propose it on its own.",
        crate::workspace_capture::TOOL => "Save a named working session for the explicitly requested current app or paired Chrome window. Propose it on its own.",
        crate::file_activity::TOOL => "Show Sage’s verified file changes for a requested local time range. Use this alone and supply the exact dates and any requested operation or absolute folder.",
        crate::stored_data::TOOL => "Show the categories and counts of information Sage retains on this Mac. Use this alone when the user asks to see their stored data.",
        crate::sage_preferences::TOOL => "Turn off one explicitly requested Sage feature. Cloud inference and wake-word listening are separate settings.",
        "organize_folder" => "Group files by extension or topic, or rename one Chrome download by date and topic. Use one call.",
        "list_directory" => {
            "List unfiltered entry names and types in one authorized folder, in bounded pages."
        }
        "search_files" => {
            "Find files by extension, filename, text, or a created or modified date range. Metadata-only search reads no file bodies."
        }
        "write_file" => {
            "Create or replace one authorized file with the exact supplied content; empty content creates an empty file."
        }
        "copy_file" => "Copy one file to a new destination.",
        "compare_files" => "Compare the contents of two files.",
        "move_file" => {
            "Move or rename one file to a new destination; a different name in the same folder renames it. Never substitute deletion."
        }
        "delete_file" => "Delete one file with an undo copy.",
        "create_folder" => "Create one folder inside an authorized location.",
        "open_application" => "Launch a named installed macOS application.",
        "close_application" => {
            "Quit a named running macOS application normally, preserving save prompts. Does not close individual documents, windows or browser tabs."
        }
        "open_user_folder" => {
            "Open one standard user folder in signed Finder without reading its contents."
        }
        "open_local_item" => {
            "Open an exact local document or folder in its default or requested installed app and verify the focused window path."
        }
        crate::document_image::TOOL => crate::document_image::DESCRIPTION,
        crate::editor_line_wrap::TOOL => crate::editor_line_wrap::DESCRIPTION,
        "show_pdf_match" => {
            "Find a literal phrase or a passage about a specified subject in an exact or current local PDF. Show verified source text in Sage's PDF viewer."
        }
        "compose_image_pdf" => {
            "Combine exact local images in their requested order into one new PDF. Verifies each page and returns the exact published path."
        }
        crate::pdf_assembly::MERGE_TOOL => {
            "Merge exact local static PDFs in the requested order into one new PDF, preserving original page content."
        }
        "export_pdf_tables" => {
            "Export ruled and aligned borderless tables from a PDF to a new XLSX using text or local OCR. Checks workbook cells and flags inferred columns."
        }
        crate::editor_watch::TOOL => {
            "Watch the current editor while the user writes. After approval, give suggestions on visible text with the local model without editing or changing focus."
        }
        "watch_browser_download" => {
            "Wait for one existing Chrome download, or find the most recent completed download, optionally by file type. Returns the verified local path."
        }
        "inspect_application" => "Read visible controls in a named foreground Mac application.",
        crate::document_review::TOOL => "Compare documents in one folder and save a cited Markdown review with the requested dimensions.",
        crate::application_capabilities::TOOL => "Find which installed Mac apps offer an operation using declared services, commands, and previously verified controls.",
        "activate_application_control" => {
            "Press one exact-label native control and verify a requested visibility change."
        }
        "type_text" => "Insert, paste or copy requested text into the focused field of a specified app. Accepts exact literal text or the full text from a verified result.",
        "set_application_control" => {
            "Set a previously learned native control to an exact Boolean or numeric value."
        }
        "set_application_toggle" => "Set one exact-label native checkbox or switch on or off.",
        "set_browser_control" => {
            "Set one exact-label checkbox, switch, or radio on the active paired page."
        }
        "fill_browser_field" => "Fill one exact-label text field on the active paired page.",
        "select_browser_option" => {
            "Choose one exact option from a labeled dropdown on the paired page."
        }
        "follow_browser_link" => "Follow one exact-label same-origin link on the paired page.",
        "activate_browser_control" => {
            "Press one exact button, tab, or menu on the paired page and verify a visibility change."
        }
        "scroll_browser_page" => "Scroll the active paired page up or down by a bounded amount.",
        "navigate_url" => "Navigate the active paired browser tab to an exact URL.",
        "open_browser_tab" => {
            "Open one public HTTPS URL or fixed local Chrome page in a new tab or window."
        }
        "ask_user" => {
            "Ask only for missing user input or a choice. Core handles operation approvals and verification."
        }
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Action, ApplicationControlValue};
    use uuid::Uuid;

    #[test]
    fn feature_registry_advertises_only_macos() {
        for feature in manifests() {
            assert_eq!(feature.supported_platforms, ["macos"], "{}", feature.id);
        }
    }

    #[test]
    fn every_enabled_tool_has_a_short_model_facing_description() {
        for tool in descriptors() {
            assert!(
                !tool.description.is_empty(),
                "{} has no model-facing description",
                tool.name
            );
            assert!(
                tool.description.len() <= 160,
                "{} description is too long",
                tool.name
            );
        }
    }

    #[test]
    fn browser_controls_are_exposed_in_the_planner_schema_and_registry() {
        let controls = descriptors()
            .into_iter()
            .find(|tool| tool.name == "browser_tab_control")
            .expect("browser controls registered");
        assert_eq!(
            controls.input_schema["properties"]["operation"]["enum"],
            serde_json::to_value(BrowserTabOperation::ALL).unwrap()
        );
        assert!(is_enabled("browser_tab_control"));
        assert!(!is_enabled("press_shortcut"));
        for query in ["", "privacy\nsettings", "\u{007f}"] {
            assert!(
                validate_enabled(&Action::FindBrowserText {
                    query: query.into()
                })
                .is_err()
            );
        }
    }

    #[test]
    fn standard_folder_opening_is_limited_to_finder_and_typed_folder_names() {
        let action = Action::OpenUserFolder {
            application: "com.apple.finder".into(),
            folder: crate::domain::UserFolder::Downloads,
        };
        assert!(validate(&action).is_ok());
        assert!(
            validate(&Action::OpenUserFolder {
                application: "com.example.OtherApp".into(),
                folder: crate::domain::UserFolder::Downloads,
            })
            .is_err()
        );
        let tool = descriptors()
            .into_iter()
            .find(|tool| tool.name == "open_user_folder")
            .unwrap();
        assert_eq!(
            tool.input_schema["properties"]["folder"]["enum"],
            json!([
                "applications",
                "desktop",
                "documents",
                "downloads",
                "movies",
                "music",
                "pictures",
                "public",
                "trash"
            ])
        );
    }

    fn action(value: ApplicationControlValue) -> Action {
        Action::SetApplicationControl {
            application: "com.example.Editor".into(),
            system_id: Uuid::new_v4(),
            system_fingerprint: "a".repeat(64),
            capability_id: "ui.control.slider.0123456789abcdef01234567".into(),
            control_id: "b".repeat(64),
            value,
        }
    }

    fn browser_field(text: String, role: &str) -> Action {
        Action::FillBrowserField {
            selector: crate::domain::ElementSelector {
                role: Some(role.into()),
                label: Some("Message".into()),
                automation_id: None,
                browser_selector: None,
            },
            text,
        }
    }

    fn browser_option(label: String) -> Action {
        Action::SelectBrowserOption {
            selector: crate::domain::ElementSelector {
                role: Some("combobox".into()),
                label: Some("Country".into()),
                automation_id: None,
                browser_selector: None,
            },
            option_label: label,
        }
    }

    fn browser_link(label: &str) -> Action {
        Action::FollowBrowserLink {
            selector: crate::domain::ElementSelector {
                role: Some("link".into()),
                label: Some(label.into()),
                automation_id: None,
                browser_selector: None,
            },
        }
    }

    fn native_text(text: &str, sensitive: bool) -> Action {
        Action::TypeText {
            application: "com.example.Editor".into(),
            selector: None,
            text: text.into(),
            sensitive,
        }
    }

    #[test]
    fn native_text_entry_is_bounded_explicit_and_rejects_sensitive_targets() {
        assert!(validate(&native_text("Hello", false)).is_ok());
        assert!(validate(&native_text(" ", false)).is_err());
        assert!(validate(&native_text("x".repeat(4097).as_str(), false)).is_err());
        assert!(validate(&native_text("password", true)).is_err());
        assert!(
            validate(&Action::TypeText {
                application: "com.example.Editor".into(),
                selector: Some(crate::domain::ElementSelector {
                    role: Some("button".into()),
                    label: Some("Search".into()),
                    automation_id: None,
                    browser_selector: None,
                }),
                text: "Search".into(),
                sensitive: false,
            })
            .is_err()
        );
        let feature = manifests()
            .into_iter()
            .find(|manifest| manifest.id == "type_text")
            .unwrap();
        assert_eq!(feature.enabled, cfg!(target_os = "macos"));
        assert_eq!(feature.supported_platforms, ["macos"]);
        let text = &feature.input_schema["properties"]["text"]["anyOf"];
        assert_eq!(text[0]["type"], "string");
        assert_eq!(text[0]["maxLength"], 4096);
        assert_eq!(text[1]["required"], json!(["from_action"]));
    }

    #[test]
    fn learned_controls_accept_only_bounded_identity_and_finite_typed_values() {
        assert!(validate(&action(ApplicationControlValue::Boolean(true))).is_ok());
        assert!(validate(&action(ApplicationControlValue::Number(0.25))).is_ok());
        assert!(validate(&action(ApplicationControlValue::Number(f64::INFINITY))).is_err());
        assert!(
            validate(&Action::SetApplicationControl {
                application: "com.example.Editor".into(),
                system_id: Uuid::nil(),
                system_fingerprint: "a".repeat(64),
                capability_id: "ui.control.slider.0123456789abcdef01234567".into(),
                control_id: "b".repeat(64),
                value: ApplicationControlValue::Boolean(false),
            })
            .is_err()
        );
    }

    #[test]
    fn learned_control_is_advertised_only_on_its_qualified_native_platform() {
        let manifest = manifests()
            .into_iter()
            .find(|manifest| manifest.id == "set_application_control")
            .unwrap();
        assert_eq!(manifest.enabled, cfg!(target_os = "macos"));
        assert_eq!(manifest.supported_platforms, ["macos"]);
        assert_eq!(
            manifest.input_schema["properties"]["value"]["type"],
            json!(["boolean", "number"])
        );
    }

    #[test]
    fn browser_field_schema_is_exact_labeled_bounded_and_origin_free() {
        assert!(validate(&browser_field("Hello".into(), "textbox")).is_ok());
        assert!(validate(&browser_field("".into(), "searchbox")).is_ok());
        assert!(validate(&browser_field("x".repeat(4097), "textbox")).is_err());
        assert!(validate(&browser_field("Hello".into(), "button")).is_err());
        assert!(
            validate(&Action::FillBrowserField {
                selector: crate::domain::ElementSelector {
                    role: Some("textbox".into()),
                    label: None,
                    automation_id: None,
                    browser_selector: None,
                },
                text: "Hello".into(),
            })
            .is_err()
        );

        let manifest = manifests()
            .into_iter()
            .find(|manifest| manifest.id == "fill_browser_field")
            .unwrap();
        assert!(manifest.enabled);
        assert!(!manifest.input_schema["properties"].get("origin").is_some());
        assert_eq!(
            manifest.input_schema["properties"]["text"]["maxLength"],
            4096
        );
    }

    #[test]
    fn browser_select_schema_requires_exact_bounded_labels_and_no_model_selector() {
        assert!(validate(&browser_option("United States".into())).is_ok());
        assert!(validate(&browser_option("".into())).is_err());
        assert!(validate(&browser_option(" United States".into())).is_err());
        assert!(validate(&browser_option("United  States".into())).is_err());
        assert!(validate(&browser_option("x".repeat(161))).is_err());
        assert!(
            validate(&Action::SelectBrowserOption {
                selector: crate::domain::ElementSelector {
                    role: Some("combobox".into()),
                    label: Some("Country".into()),
                    automation_id: None,
                    browser_selector: Some("select#country".into()),
                },
                option_label: "United States".into(),
            })
            .is_err()
        );
        let manifest = manifests()
            .into_iter()
            .find(|manifest| manifest.id == "select_browser_option")
            .unwrap();
        assert!(manifest.enabled);
        assert!(!manifest.input_schema["properties"].get("origin").is_some());
        assert_eq!(
            manifest.input_schema["properties"]["option_label"]["maxLength"],
            160
        );
    }

    #[test]
    fn browser_link_schema_accepts_only_a_bounded_exact_anchor_label() {
        assert!(validate(&browser_link("Application deadline")).is_ok());
        assert!(validate(&browser_link(" ")).is_err());
        assert!(
            validate(&Action::FollowBrowserLink {
                selector: crate::domain::ElementSelector {
                    role: Some("button".into()),
                    label: Some("Open".into()),
                    automation_id: None,
                    browser_selector: None,
                },
            })
            .is_err()
        );
        let manifest = manifests()
            .into_iter()
            .find(|manifest| manifest.id == "follow_browser_link")
            .unwrap();
        assert!(manifest.enabled);
        assert_eq!(manifest.effects, ["external_commitment"]);
        assert_eq!(manifest.input_schema["required"], json!(["selector"]));
    }

    #[test]
    fn browser_activation_rejects_unbounded_or_raw_selectors_and_requires_semantic_roles() {
        let selector = |role: &str, label: &str| crate::domain::ElementSelector {
            role: Some(role.into()),
            label: Some(label.into()),
            automation_id: None,
            browser_selector: None,
        };
        let activation = |selector, expected_selector| Action::ActivateBrowserControl {
            selector,
            expected_selector,
            expected_visible: true,
        };
        assert!(
            validate(&activation(
                selector("button", "Preferences"),
                selector("dialog", "Settings")
            ))
            .is_ok()
        );
        for invalid in [
            activation(
                selector("link", "Preferences"),
                selector("dialog", "Settings"),
            ),
            activation(
                selector("button", " Preferences"),
                selector("dialog", "Settings"),
            ),
            activation(
                selector("button", "Preferences"),
                selector("dialog", &"x".repeat(161)),
            ),
            activation(
                selector("button", "Preferences"),
                crate::domain::ElementSelector {
                    browser_selector: Some("#private".into()),
                    ..selector("dialog", "Settings")
                },
            ),
        ] {
            assert!(validate(&invalid).is_err());
        }
    }
}
