//! Validate public browser destinations and compare the exact address returned
//! by the authenticated Chrome companion. Opening does not inspect page content.
use crate::{CoreError, CoreResult};

pub(crate) const FEATURE: &str = "browser_tab_opening_v2";

pub const CHROME_INTERNAL_PAGES: [&str; 4] = [
    "chrome://newtab/",
    "chrome://history/",
    "chrome://downloads/",
    "chrome://bookmarks/",
];

pub fn is_chrome_internal_page(value: &str) -> bool {
    CHROME_INTERNAL_PAGES.contains(&value)
}

pub(crate) fn recordable_address(address: &str) -> bool {
    let Ok(parsed) = url(address) else {
        return false;
    };
    let sensitive_parameter = |key: &str| {
        let key = key.to_ascii_lowercase().replace('-', "_");
        matches!(
            key.as_str(),
            "auth"
                | "authorization"
                | "bearer"
                | "code"
                | "credential"
                | "password"
                | "secret"
                | "session"
                | "session_id"
                | "signature"
                | "token"
                | "key"
                | "api_key"
                | "apikey"
        ) || [
            "_token",
            "_secret",
            "_signature",
            "_credential",
            "_password",
        ]
        .iter()
        .any(|suffix| key.ends_with(suffix))
    };
    !is_chrome_internal_page(address)
        && crate::redaction::redact_for_persistence(address) == address
        && !parsed
            .query_pairs()
            .any(|(key, _)| sensitive_parameter(&key))
        && parsed.fragment().is_none_or(|fragment| {
            !url::form_urlencoded::parse(
                fragment
                    .rsplit_once('?')
                    .map_or(fragment, |(_, query)| query)
                    .as_bytes(),
            )
            .any(|(key, _)| sensitive_parameter(&key))
        })
}

pub fn url(value: &str) -> CoreResult<url::Url> {
    if value.is_empty()
        || value.len() > 4096
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
        || value.contains('\\')
    {
        return Err(CoreError::InvalidAction(
            "Specify one public HTTPS URL".into(),
        ));
    }
    let url = url::Url::parse(value)
        .map_err(|_| CoreError::InvalidAction("Specify one public HTTPS URL".into()))?;
    if is_chrome_internal_page(value) && url.as_str() == value {
        return Ok(url);
    }
    // Queries and fragments are part of the exact, approved navigation, not
    // provider configuration. Keep the public-host policy without applying
    // the provider endpoint's query prohibition to an ordinary browser URL.
    let mut destination = url.clone();
    destination.set_query(None);
    destination.set_fragment(None);
    crate::network::public_url(destination.as_str())?;
    if let Some(url::Host::Domain(host)) = url.host()
        && (!host.contains('.')
            || [".localhost", ".local", ".internal"]
                .iter()
                .any(|suffix| host.ends_with(suffix)))
    {
        return Err(CoreError::InvalidAction(
            "Specify a public website domain".into(),
        ));
    }
    Ok(url)
}

/// Return the approval resource used by both Core and the Chrome companion.
/// Fixed Chrome pages use the exact URL as their resource, avoiding an opaque
/// `null` origin that would otherwise merge unrelated internal pages.
pub fn resource_origin(value: &str) -> CoreResult<String> {
    let destination = url(value)?;
    if is_chrome_internal_page(value) {
        Ok(value.to_owned())
    } else {
        Ok(destination.origin().ascii_serialization())
    }
}

/// Browsers commonly add www while opening a bare domain. Only that host
/// change is accepted; scheme, port, path, query and fragment stay exact.
pub fn matches_destination(requested: &str, observed: &str) -> bool {
    if is_chrome_internal_page(requested) || is_chrome_internal_page(observed) {
        return requested == observed;
    }
    let (Ok(requested), Ok(mut observed)) = (url(requested), url(observed)) else {
        return false;
    };
    if observed.host_str()
        == requested
            .host_str()
            .map(|host| format!("www.{host}"))
            .as_deref()
        && observed.set_host(requested.host_str()).is_err()
    {
        return false;
    }
    observed == requested
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_opening_uses_exact_bounded_public_addresses() {
        for value in [
            "https://www.google.com/search?q=youtube",
            "https://www.youtube.com/results?search_query=rust%20tutorials",
            "https://example.com/guide#section",
        ] {
            assert!(url(value).is_ok(), "{value}");
            assert!(matches_destination(value, value));
        }
        assert!(!matches_destination(
            "https://www.google.com/search?q=youtube",
            "https://www.google.com/search?q=other"
        ));
        for value in [
            "file:///tmp/private",
            "javascript:alert(1)",
            "https://user:pass@example.com/",
            "https://localhost/",
            "https://127.0.0.2/",
            "https://169.254.169.254/",
            "https://printer.local/",
            "https://file/",
            "https://example.com/ then delete",
            "https://example.com\\@private.local/",
        ] {
            assert!(url(value).is_err(), "{value}");
        }
        assert!(matches_destination(
            "https://youtube.com/",
            "https://www.youtube.com/"
        ));
        for observed in [
            "http://youtube.com/",
            "https://youtube.com.evil.com/",
            "https://youtube.com/watch",
            "https://www.youtube.com/?token=secret",
            "https://www.youtube.com:8443/",
        ] {
            assert!(
                !matches_destination("https://youtube.com/", observed),
                "{observed}"
            );
        }
    }

    #[test]
    fn only_fixed_chrome_utility_pages_are_allowed_as_internal_destinations() {
        for page in CHROME_INTERNAL_PAGES {
            assert_eq!(url(page).unwrap().as_str(), page);
            assert_eq!(resource_origin(page).unwrap(), page);
            assert!(matches_destination(page, page));
            assert!(!matches_destination(page, "chrome://settings/"));
        }
        for page in [
            "chrome://settings/",
            "chrome://extensions/",
            "file:///tmp/private",
        ] {
            assert!(url(page).is_err(), "{page}");
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn browser_open_uses_only_the_negotiated_companion_and_verifies_the_new_tab() {
        use crate::domain::TaskStatus;
        use sage_protocol::sage::ipc::v2 as wire;
        use serde_json::{Value, json};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::{
            sync::mpsc,
            time::{Duration, timeout},
        };

        for scenario in [
            "success",
            "cold_start",
            "restart_reconnect",
            "stop_waiting",
            "new_window",
            "wrong_window",
            "launch_failed",
            "wrong_url",
            "wrong_binding",
            "not_new",
            "missing_tab_id",
            "missing_binding",
            "verification_unavailable",
            "companion_missing",
            "feature_missing",
        ] {
            let (_data, core) = crate::preparation::tests::core();
            let native_session = uuid::Uuid::new_v4().to_string();
            let browser_session = uuid::Uuid::new_v4().to_string();
            let (native_sender, mut native_requests) = mpsc::channel::<wire::AdapterRequest>(8);
            let (browser_sender, mut browser_requests) = mpsc::channel::<wire::AdapterRequest>(8);
            let mut target = crate::preparation::tests::target();
            target.identifier = "com.google.Chrome".into();
            target.bundle_path = "/Applications/Google Chrome.app".into();
            core.adapters
                .register(
                    "native",
                    &native_session,
                    wire::ClientKind::Macos as i32,
                    crate::execution::bridge::AdapterEndpoint {
                        requests: native_sender,
                        cancellations: None,
                        terminate: tokio::sync::watch::channel(false).0,
                    },
                    &[],
                )
                .await
                .unwrap();
            let mut delayed_browser_sender = Some(browser_sender);
            if !matches!(
                scenario,
                "companion_missing" | "cold_start" | "restart_reconnect" | "stop_waiting"
            ) {
                let browser_features = if scenario == "feature_missing" {
                    Vec::new()
                } else {
                    vec!["browser_tab_opening_v2".into()]
                };
                core.adapters
                    .register(
                        "browser",
                        &browser_session,
                        wire::ClientKind::Browser as i32,
                        crate::execution::bridge::AdapterEndpoint {
                            requests: delayed_browser_sender.take().unwrap(),
                            cancellations: None,
                            terminate: tokio::sync::watch::channel(false).0,
                        },
                        &browser_features,
                    )
                    .await
                    .unwrap();
            }

            let native_core = core.clone();
            let native_target = target.clone();
            let native_session_for_worker = native_session.clone();
            let browser_session_for_startup = browser_session.clone();
            let launches = Arc::new(AtomicUsize::new(0));
            let observed_launches = launches.clone();
            let native_worker = tokio::spawn(async move {
                while let Some(request) = native_requests.recv().await {
                    assert!(matches!(
                        request.operation.as_str(),
                        "application_identity" | "observe_application" | "execute"
                    ));
                    let is_observation = request.operation == "observe_application";
                    let is_launch = request.operation == "execute";
                    if is_launch {
                        assert_eq!(observed_launches.fetch_add(1, Ordering::SeqCst), 0);
                        let payload: Value = serde_json::from_str(&request.json).unwrap();
                        assert_eq!(payload["action"]["type"], "open_application");
                        assert_eq!(payload["action"]["application"], "com.google.Chrome");
                        assert!(
                            payload["action"].get("url").is_none(),
                            "the native launch never receives a URL"
                        );
                        assert!(request.grant.is_some());
                        if matches!(scenario, "cold_start" | "restart_reconnect") {
                            let startup_core = native_core.clone();
                            let startup_session = browser_session_for_startup.clone();
                            let requests = delayed_browser_sender.take().unwrap();
                            tokio::spawn(async move {
                                tokio::time::sleep(if scenario == "restart_reconnect" {
                                    Duration::from_secs(9)
                                } else {
                                    Duration::from_millis(50)
                                })
                                .await;
                                startup_core
                                    .adapters
                                    .register(
                                        "browser",
                                        &startup_session,
                                        wire::ClientKind::Browser as i32,
                                        crate::execution::bridge::AdapterEndpoint {
                                            requests,
                                            cancellations: None,
                                            terminate: tokio::sync::watch::channel(false).0,
                                        },
                                        &["browser_tab_opening_v2".into()],
                                    )
                                    .await
                                    .unwrap();
                            });
                        }
                    }
                    let launch_failed = is_launch && scenario == "launch_failed";
                    native_core
                        .adapters
                        .complete(
                            &native_session_for_worker,
                            wire::AdapterResult {
                                request_id: request.request_id,
                                success: !launch_failed,
                                error: if launch_failed {
                                    "Chrome launch failed".into()
                                } else {
                                    String::new()
                                },
                                json: "{}".into(),
                                application_target: Some(native_target.to_wire()),
                                observed_process_id: if is_observation { 123 } else { 0 },
                                effect_state: if is_launch && !launch_failed {
                                    wire::AdapterEffectState::Dispatched as i32
                                } else {
                                    wire::AdapterEffectState::NotDispatched as i32
                                },
                            },
                        )
                        .await
                        .unwrap();
                }
            });

            let dispatches = Arc::new(AtomicUsize::new(0));
            let observed_dispatches = dispatches.clone();
            let browser_core = core.clone();
            let browser_session_for_worker = browser_session.clone();
            let expects_window = matches!(scenario, "new_window" | "wrong_window");
            let expected_url = if expects_window {
                "https://www.youtube.com/"
            } else {
                "https://www.google.com/search?q=youtube"
            };
            let browser_worker = tokio::spawn(async move {
                while let Some(request) = browser_requests.recv().await {
                    let result = match request.operation.as_str() {
                        "execute" => {
                            assert_eq!(observed_dispatches.fetch_add(1, Ordering::SeqCst), 0);
                            let grant = request.grant.as_ref().expect("typed browser grant");
                            assert_eq!(grant.domain, "browser");
                            let payload: Value = serde_json::from_str(&request.json).unwrap();
                            assert_eq!(payload["action"]["type"], "open_browser_tab");
                            assert_eq!(payload["action"]["application"], "com.google.Chrome");
                            assert_eq!(payload["action"]["url"], expected_url);
                            assert_eq!(payload["action"]["new_window"], expects_window);
                            let receipt = if scenario == "missing_binding" {
                                json!({"dispatch_ms":1})
                            } else {
                                json!({"binding_id":request.request_id,"dispatch_ms":1})
                            };
                            wire::AdapterResult {
                                request_id: request.request_id,
                                success: true,
                                json: receipt.to_string(),
                                effect_state: wire::AdapterEffectState::Dispatched as i32,
                                ..Default::default()
                            }
                        }
                        "observe_open_tab" => {
                            assert_eq!(observed_dispatches.load(Ordering::SeqCst), 1);
                            let payload: Value = serde_json::from_str(&request.json).unwrap();
                            assert_eq!(payload["url"], expected_url);
                            if scenario == "verification_unavailable" {
                                wire::AdapterResult {
                                    request_id: request.request_id,
                                    success: false,
                                    error: "Chrome could not expose the new tab address".into(),
                                    effect_state: wire::AdapterEffectState::NotDispatched as i32,
                                    ..Default::default()
                                }
                            } else {
                                let binding = if scenario == "wrong_binding" {
                                    uuid::Uuid::new_v4().to_string()
                                } else {
                                    payload["binding_id"].as_str().unwrap().to_owned()
                                };
                                let observed_url = if scenario == "wrong_url" {
                                    "https://www.google.com/search?q=other"
                                } else {
                                    expected_url
                                };
                                let mut value = json!({
                                    "binding_id":binding,
                                    "url":observed_url,
                                    "new_tab":scenario != "not_new",
                                    "new_window":expects_window && scenario != "wrong_window",
                                    "window_id":101,
                                    "tab_id":21,
                                    "navigation_verified_ms":3,
                                });
                                if scenario == "missing_tab_id" {
                                    value.as_object_mut().unwrap().remove("tab_id");
                                }
                                wire::AdapterResult {
                                    request_id: request.request_id,
                                    success: true,
                                    json: value.to_string(),
                                    effect_state: wire::AdapterEffectState::NotDispatched as i32,
                                    ..Default::default()
                                }
                            }
                        }
                        other => panic!("Unexpected browser operation {other}"),
                    };
                    browser_core
                        .adapters
                        .complete(&browser_session_for_worker, result)
                        .await
                        .unwrap();
                }
            });

            let task_id = core
                .submit_task(if expects_window {
                    "Open YouTube in a new Chrome window"
                } else {
                    "open chrome and search youtube"
                })
                .await
                .unwrap();
            let finished = timeout(Duration::from_secs(42), async {
                let mut stopped = false;
                loop {
                    let task = core
                        .snapshot(true)
                        .await
                        .tasks
                        .into_iter()
                        .find(|task| task.id == task_id)
                        .unwrap();
                    if !task.status.is_active() {
                        break task;
                    }
                    if scenario == "stop_waiting" && !stopped && task.completed_count() == 1 {
                        core.control_task(task_id, TaskStatus::Cancelled)
                            .await
                            .unwrap();
                        stopped = true;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let verified = matches!(
                scenario,
                "success" | "cold_start" | "restart_reconnect" | "new_window"
            );
            assert_eq!(
                finished.status == TaskStatus::Succeeded,
                verified,
                "{scenario}: {finished:?}"
            );
            assert_eq!(
                finished.completed_count(),
                usize::from(scenario != "launch_failed") + usize::from(verified),
                "{scenario}"
            );
            assert_eq!(
                dispatches.load(Ordering::SeqCst),
                usize::from(!matches!(
                    scenario,
                    "companion_missing" | "feature_missing" | "launch_failed" | "stop_waiting"
                )),
                "{scenario}: no native fallback or repeated dispatch"
            );
            assert_eq!(
                launches.load(Ordering::SeqCst),
                1,
                "{scenario}: Chrome is launched at most once"
            );
            assert!(
                core.snapshot(true)
                    .await
                    .pending_approvals
                    .iter()
                    .all(|approval| approval.task_id != task_id)
            );
            native_worker.abort();
            browser_worker.abort();
        }
    }
}
