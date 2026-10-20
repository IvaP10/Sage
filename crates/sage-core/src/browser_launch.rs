//! Opening a public URL uses the signed native application adapter. This
//! grants no access to existing tabs, page content, or the browser companion.
use crate::{CoreError, CoreResult};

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

/// Browsers commonly add www while opening a bare domain. Only that host
/// change is accepted; scheme, port, path, query and fragment stay exact.
pub fn matches_destination(requested: &str, observed: &str) -> bool {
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

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn direct_browser_request_uses_session_grant_and_independent_verification_without_a_second_approval()
     {
        use crate::domain::TaskStatus;
        use sage_protocol::sage::ipc::v2 as wire;
        use serde_json::json;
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
            "search_success",
            "wrong_url",
            "not_new",
            "wrong_binding",
            "wrong_identity",
            "not_negotiated",
        ] {
            let (_data, core) = crate::preparation::tests::core();
            let session = uuid::Uuid::new_v4().to_string();
            let (sender, mut requests) = mpsc::channel::<wire::AdapterRequest>(8);
            let mut target = crate::preparation::tests::target();
            target.identifier = "com.google.Chrome".into();
            target.bundle_path = "/Applications/Google Chrome.app".into();
            let features = if scenario == "not_negotiated" {
                vec![]
            } else {
                vec![
                    "browser_tab_opening_v1".into(),
                    "native_readiness_v1".into(),
                ]
            };
            core.adapters
                .register(
                    "native",
                    &session,
                    wire::ClientKind::Macos as i32,
                    crate::execution::bridge::AdapterEndpoint {
                        requests: sender,
                        cancellations: None,
                        terminate: tokio::sync::watch::channel(false).0,
                    },
                    &features,
                )
                .await
                .unwrap();
            let dispatches = Arc::new(AtomicUsize::new(0));
            let observed_dispatches = dispatches.clone();
            let running = core.clone();
            let binding_id = uuid::Uuid::new_v4().to_string();
            let destination = if scenario == "search_success" {
                "https://www.google.com/search?q=youtube"
            } else {
                "https://youtube.com/"
            };
            let worker = tokio::spawn(async move {
                while let Some(request) = requests.recv().await {
                    let mut identity = target.clone();
                    let payload: serde_json::Value = serde_json::from_str(&request.json).unwrap();
                    let json = match request.operation.as_str() {
                        "readiness" => json!({"accessibility_allowed":true}),
                        "application_identity" => {
                            assert!(request.grant.is_none());
                            json!({})
                        }
                        "execute" => {
                            assert_eq!(observed_dispatches.fetch_add(1, Ordering::SeqCst), 0);
                            let grant = request.grant.as_ref().unwrap();
                            assert_eq!(grant.worker_session, session);
                            assert_eq!(grant.domain, "native");
                            assert_eq!(grant.operations.len(), 2);
                            assert_eq!(request.application_target, Some(target.to_wire()));
                            assert_eq!(
                                payload["action"],
                                json!({"type":"open_browser_tab","application":"com.google.Chrome","url":destination})
                            );
                            json!({"binding_id":binding_id,"url_dispatched":true,"dispatch_ms":1})
                        }
                        "observe_browser_tab" => {
                            assert_eq!(observed_dispatches.load(Ordering::SeqCst), 1);
                            assert!(request.grant.is_none());
                            assert_eq!(payload["binding_id"], binding_id);
                            if scenario == "wrong_identity" {
                                identity.code_digests = vec!["cd".repeat(20)];
                                identity.code_digest =
                                    crate::application_target::ApplicationTarget::code_set_digest(
                                        &identity.code_digests,
                                    );
                            }
                            json!({"binding_id":if scenario=="wrong_binding" { "another-binding" } else { &binding_id },
                                "url":if scenario=="wrong_url" { "https://youtube.com.evil.com/" } else if scenario == "search_success" { destination } else { "https://www.youtube.com/" },
                                "new_tab":scenario!="not_new","navigation_verified_ms":3})
                        }
                        other => panic!("Unexpected operation {other}"),
                    };
                    running
                        .adapters
                        .complete(
                            &session,
                            wire::AdapterResult {
                                request_id: request.request_id,
                                success: true,
                                json: json.to_string(),
                                application_target: Some(identity.to_wire()),
                                observed_process_id: 123,
                                ..Default::default()
                            },
                        )
                        .await
                        .unwrap();
                }
            });
            let task_id = core
                .submit_task(if scenario == "search_success" {
                    "open chrome and search youtube"
                } else {
                    "open a new tab in chrome and open youtube.com"
                })
                .await
                .unwrap();
            let finished = timeout(Duration::from_secs(5), async {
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
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                finished.status == TaskStatus::Succeeded,
                matches!(scenario, "success" | "search_success"),
                "{scenario}: {finished:?}"
            );
            assert_eq!(
                finished.completed_count(),
                usize::from(matches!(scenario, "success" | "search_success"))
            );
            assert_eq!(
                dispatches.load(Ordering::SeqCst),
                usize::from(scenario != "not_negotiated"),
                "{scenario}"
            );
            assert!(
                core.snapshot(true)
                    .await
                    .pending_approvals
                    .iter()
                    .all(|approval| approval.task_id != task_id)
            );
            worker.abort();
        }
    }
}
