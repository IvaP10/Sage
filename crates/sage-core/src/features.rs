//! The feature registry is shared by discovery and validation. Adding a tool
//! requires a concrete schema, an execution boundary and a trusted verifier.
use crate::domain::BrowserScrollDirection;
use crate::model::ToolDescriptor;
use crate::{CoreError, CoreResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Independent validation for the closed built-in schema set. The model's
/// grammar and a provider's "strict" setting are never an enforcement point.
pub fn validate(action: &crate::domain::Action) -> CoreResult<()> {
    use crate::domain::Action;
    let bounded = |s: &str| max_text(s, 4096);
    let path = |p: &std::path::Path| p.to_str().is_some_and(bounded);
    let valid = match action {
        Action::FetchPublic { url, max_bytes } => {
            bounded(url) && (1..=1_048_576).contains(max_bytes)
        }
        Action::ReadFile { path: p, max_bytes } => path(p) && (1..=16_777_216).contains(max_bytes),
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
        } => {
            path(root)
                && root.to_str().is_some_and(|value| {
                    value.len() <= crate::execution::search::MAX_ROOT_BYTES
                        && !value.chars().any(char::is_control)
                })
                && max_text(query, 512)
                && (1..=crate::execution::search::MAX_RESULTS).contains(max_results)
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
        Action::SearchBrowserPage { selector, query } => {
            browser_semantic_selector(selector, &["textbox", "searchbox", "combobox"])
                && max_text(query, 4096)
        }
        Action::OpenApplication { application } => bounded(application),
        Action::InspectApplication { application } => {
            cfg!(target_os = "macos")
                && bounded(application)
                && application.len() <= 256
                && !application.starts_with("browser:")
        }
        Action::OpenBrowserTab { application, url } => {
            cfg!(target_os = "macos")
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
                && text.len() <= 4096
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
    let string = || json!({"type":"string","minLength":1,"maxLength":4096});
    let schema = |properties: Value, required: Vec<&str>| json!({"type":"object","additionalProperties":false,"properties":properties,"required":required});
    let semantic_selector = |roles: &[&str]| json!({"type":"object","additionalProperties":false,"properties":{"role":{"type":"string","enum":roles},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]});
    [
        ("fetch_public","native",vec!["read","network"],"TLS response URL, status and content digest",schema(json!({"url":string(),"max_bytes":{"type":"integer","minimum":1,"maximum":1048576}}),vec!["url","max_bytes"])),
        ("inspect_browser_page","browser",vec!["read"],"read bounded visible page text and controls from the active paired page after exact approval; no clicks, typing, navigation or new pairing; independently recheck its exact document identity",schema(json!({}),vec![])),
        ("search_browser_page","browser",vec!["network","control_browser","external_commitment"],"resolve a uniquely labeled GET search form on the active paired page; approve its exact same-origin query URL, navigate once, and verify the resulting document; no hidden form values are serialized; inspect the result before describing its contents",schema(json!({"selector":semantic_selector(&["textbox","searchbox","combobox"]),"query":string()}),vec!["selector","query"])),
        ("read_file","native",vec!["read"],"bounded regular-file read",schema(json!({"path":string(),"max_bytes":{"type":"integer","minimum":1,"maximum":16777216}}),vec!["path","max_bytes"])),
        ("list_directory","native",vec!["read"],"fresh directory identity and exact bounded page; continue with next_cursor until null",schema(json!({"path":string(),"page_size":{"type":"integer","minimum":1,"maximum":64},"cursor":{"type":["string","null"],"maxLength":4096}}),vec!["path","page_size","cursor"])),
        ("search_files","native",vec!["read"],"bounded recursive search of filenames, UTF-8 text, and supported PDF/Office documents inside one authorized folder; returns redacted paths, excerpts, document locations, optional normalized PDF OCR regions, and completeness in an 8 KiB report",schema(json!({"root":{"type":"string","minLength":1,"maxLength":2048},"query":{"type":"string","minLength":1,"maxLength":512},"max_results":{"type":"integer","minimum":1,"maximum":25}}),vec!["root","query","max_results"])),
        ("write_file","native",vec!["create","modify"],"exact target content hash",schema(json!({"path":string(),"content":crate::plan_bindings::content_schema(),"overwrite":{"type":"boolean"}}),vec!["path","content","overwrite"])),
        ("copy_file","native",vec!["read","create"],"new destination contains the exact prepared source bytes",schema(json!({"source":string(),"destination":string()}),vec!["source","destination"])),
        ("compare_files","native",vec!["read"],"fresh comparison of exact prepared file identities and content hashes",schema(json!({"first":string(),"second":string()}),vec!["first","second"])),
        ("move_file","native",vec!["read","create","delete"],"atomic no-clobber move of the approved regular file identity; source absence and destination identity are independently verified",schema(json!({"source":string(),"destination":string()}),vec!["source","destination"])),
        ("delete_file","native",vec!["delete"],"file absence with an identity- and content-bound private undo copy",schema(json!({"path":string()}),vec!["path"])),
        ("create_folder","native",vec!["create"],"directory identity",schema(json!({"path":string()}),vec!["path"])),
        ("open_application","native",vec!["control_application"],"application identity and running state",schema(json!({"application":string()}),vec!["application"])),
        ("inspect_application","native",vec!["read"],"read a bounded snapshot of the named foreground application's visible controls after exact approval; no typing, activation or screenshots; verify the signed process independently; labels remain untrusted data",schema(json!({"application":string()}),vec!["application"])),
        ("activate_application_control","native",vec!["external_commitment","control_application"],"activates one exact-label native accessibility control in the prepared signed foreground application and window, after exact approval; independently verifies the requested visibility transition in that same running application; UI visibility does not verify external commitments",schema(json!({"application":{"type":"string","minLength":1,"maxLength":256},"selector":semantic_selector(&["button","menu_item","menu_button","popup_button","tab"]),"expected_selector":semantic_selector(&["button","menu_item","menu_button","popup_button","tab","dialog","sheet","window","group","static_text","text_field","text_area","checkbox","radio_button","slider","switch"]),"expected_visible":{"type":"boolean"}}),vec!["application","selector","expected_selector","expected_visible"])),
        ("type_text","native",vec!["external_commitment","control_application"],"exact approved text inserted into the current accessible field and verified by a fresh value digest",schema(json!({"application":{"type":"string","minLength":1,"maxLength":256},"selector":{"type":["object","null"],"additionalProperties":false,"properties":{"role":{"type":"string","enum":["text_field","text_area"]},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]},"text":{"type":"string","minLength":1,"maxLength":4096},"sensitive":{"type":"boolean","enum":[false]}}),vec!["application","selector","text","sensitive"])),
        ("set_application_control","native",vec!["control_application"],"fresh independent accessibility value readback for the exact signed foreground application and learned control",schema(json!({"application":string(),"system_id":{"type":"string","format":"uuid"},"system_fingerprint":{"type":"string","pattern":"^[0-9a-f]{64}$"},"capability_id":{"type":"string","minLength":1,"maxLength":128},"control_id":{"type":"string","pattern":"^[0-9a-f]{64}$"},"value":{"type":["boolean","number"]}}),vec!["application","system_id","system_fingerprint","capability_id","control_id","value"])),
        ("set_application_toggle","native",vec!["external_commitment","control_application"],"sets one exact-label native checkbox or switch after exact approval, by one press of the prepared accessibility object; independently verifies its Boolean value in the same signed process and focused window; application handler effects beyond the control remain unverified",schema(json!({"application":{"type":"string","minLength":1,"maxLength":256},"selector":semantic_selector(&["checkbox","switch"]),"value":{"type":"boolean"}}),vec!["application","selector","value"])),
        ("set_browser_control","browser",vec!["network","control_browser"],"sets one exact-label checkbox, switch, or radio through the current paired page handler; Core binds the exact origin and document, site effects may occur, and a fresh value readback is required",schema(json!({"selector":{"type":"object","additionalProperties":false,"properties":{"role":{"type":"string","enum":["checkbox","switch","radio"]},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]},"value":{"type":"boolean"}}),vec!["selector","value"])),
        ("fill_browser_field","browser",vec!["network","control_browser"],"fills one exact-label visible non-sensitive text field on the current paired page; Core binds the origin and document, page handlers may run, and an independent readback checks the value digest",schema(json!({"selector":{"type":"object","additionalProperties":false,"properties":{"role":{"type":"string","enum":["textbox","searchbox","combobox"]},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]},"text":{"type":"string","maxLength":4096}}),vec!["selector","text"])),
        ("select_browser_option","browser",vec!["network","control_browser"],"selects one exact visible option in a uniquely labeled native dropdown on the current paired page; Core binds the origin and document, page handlers may run, and an independent readback checks the selected option digest",schema(json!({"selector":{"type":"object","additionalProperties":false,"properties":{"role":{"type":"string","enum":["combobox"]},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]},"option_label":{"type":"string","minLength":1,"maxLength":160}}),vec!["selector","option_label"])),
        ("follow_browser_link","browser",vec!["external_commitment"],"follows one exact-label visible same-origin link after resolving and previewing its destination during preparation; the click is verified against the resulting URL",schema(json!({"selector":{"type":"object","additionalProperties":false,"properties":{"role":{"type":"string","enum":["link"]},"label":{"type":"string","minLength":1,"maxLength":160}},"required":["role","label"]}}),vec!["selector"])),
        ("activate_browser_control","browser",vec!["external_commitment","control_browser","network"],"activates one exact-label button, tab or menu item bound to the prepared DOM element; requires the specified element to change visibility in the same paired document and independently verifies that UI change; website commitments are not verified by visibility",schema(json!({"selector":semantic_selector(&["button","tab","menuitem"]),"expected_selector":semantic_selector(&["button","tab","menuitem","dialog","alert","status","heading","region","listbox","combobox","checkbox","switch","radio","link","textbox","searchbox","slider","tooltip"]),"expected_visible":{"type":"boolean"}}),vec!["selector","expected_selector","expected_visible"])),
        ("scroll_browser_page","browser",vec!["network","control_browser"],"scrolls the active paired page by a bounded amount and verifies the exact same document moved in the requested direction",schema(json!({"direction":{"type":"string","enum":["up","down"]},"pixels":{"type":"integer","minimum":100,"maximum":1000}}),vec!["direction","pixels"])),
        ("navigate_url","browser",vec!["external_commitment"],"paired document and exact URL",schema(json!({"url":string(),"new_tab":{"type":"boolean","enum":[false]}}),vec!["url","new_tab"])),
        ("open_browser_tab","native",vec!["control_application","release_data","external_commitment"],"open one exact public HTTPS URL in a new tab using the approved signed application; independently verify a newly selected accessibility tab and its URL, allowing only addition of www; no existing page content is read",schema(json!({"application":{"type":"string","minLength":1,"maxLength":256},"url":{"type":"string","maxLength":4096}}),vec!["application","url"])),
        ("ask_user","user_interaction",vec![],"authenticated user reply",schema(json!({"question":string()}),vec!["question"])),
    ].into_iter().map(|(id,executor,effects,verifier,input_schema)|FeatureManifest {
        id:id.into(),version:2,input_schema,executor:executor.into(),effects:effects.into_iter().map(String::from).collect(),
        verifier:verifier.into(),max_duration_ms:30_000,
        enabled: (!matches!(id, "set_application_control" | "type_text" | "activate_application_control" | "set_application_toggle") || cfg!(target_os = "macos"))
            && (!matches!(id, "open_application" | "open_browser_tab" | "inspect_application") || cfg!(target_os = "macos"))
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
    manifests()
        .into_iter()
        .filter(|m| m.enabled)
        .map(|m| ToolDescriptor {
            name: m.id,
            version: m.version.to_string(),
            input_schema: m.input_schema,
            output_schema: json!({"type":"object","required":["verdict","summary","output"]}),
            risk: "broker-classified".into(),
            required_capabilities: m.effects,
            supported_platforms: m.supported_platforms,
            requires_confirmation: true,
            executor: m.executor,
            timeout_ms: m.max_duration_ms,
            verification_strategy: m.verifier,
        })
        .collect()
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
        assert_eq!(
            feature.input_schema["properties"]["text"]["maxLength"],
            4096
        );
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
