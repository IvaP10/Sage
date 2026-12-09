//! Session-bound adapter RPC. Only the broker may request execution; adapters
//! cannot submit tasks, approve actions, or inject trusted planning constraints.
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex as SyncMutex};

use async_trait::async_trait;
use chrono::Utc;
use prost::Message;
use sage_protocol::sage::ipc::v2 as wire;
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::time::{Duration, timeout};
use uuid::Uuid;

use super::{ExecutionReceipt, Executor, PlatformController};
use crate::capability::CapabilityGrant;
use crate::compiler::{CompiledAction, ImplementationCandidate};
use crate::context::ContextObservation;
use crate::domain::{
    Action, ActionProposal, Condition, ExecutionDomain, ExpectedOutcome, Provenance,
    ProvenanceSource, TrustClass,
};
use crate::error::{CoreError, CoreResult};
use crate::observation::{DeterministicObserver, Evidence, Observation, Observer};

#[derive(Clone)]
pub struct AdapterEndpoint {
    pub requests: mpsc::Sender<wire::AdapterRequest>,
    pub cancellations: Option<mpsc::Sender<wire::AdapterCancel>>,
    pub terminate: tokio::sync::watch::Sender<bool>,
}

struct Session {
    id: String,
    endpoint: AdapterEndpoint,
    features: BTreeSet<String>,
}

#[derive(Debug, Clone)]
pub struct EffectBinding {
    pub task_id: Uuid,
    pub action_id: Uuid,
    pub action_digest: String,
}

#[derive(Clone)]
struct RequestIdentity {
    session: String,
    binding: Option<EffectBinding>,
    expires_at_unix_ms: i64,
    diagram_frame: bool,
}

struct Pending {
    identity: RequestIdentity,
    endpoint: AdapterEndpoint,
    sender: oneshot::Sender<wire::AdapterResult>,
}

struct Retired {
    identity: RequestIdentity,
    expects_ack: bool,
    acknowledged: bool,
    replied: bool,
}

#[derive(Default)]
struct Requests {
    pending: HashMap<String, Pending>,
    retired: HashMap<String, Retired>,
}

/// This is transport evidence, not verification of the requested postcondition.
#[derive(Debug)]
pub struct LateAdapterResult {
    pub session: String,
    pub binding: Option<EffectBinding>,
    pub response: wire::AdapterResult,
    pub never_sent: bool,
}

struct PendingGuard<'a> {
    requests: &'a SyncMutex<Requests>,
    id: String,
}
impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut requests) = self.requests.lock()
            && let Some(pending) = requests.pending.remove(&self.id)
        {
            let cancel = wire::AdapterCancel {
                request_id: self.id.clone(),
                expires_at_unix_ms: pending.identity.expires_at_unix_ms,
            };
            let expects_ack = pending.endpoint.cancellations.is_some();
            requests.retired.insert(
                self.id.clone(),
                Retired {
                    identity: pending.identity,
                    expects_ack,
                    acknowledged: false,
                    replied: false,
                },
            );
            if let Some(control) = pending.endpoint.cancellations
                && control.try_send(cancel).is_err()
            {
                // A saturated control lane cannot silently discard revocation.
                // Disconnect makes the native peer cancel its session's workers.
                let _ = pending.endpoint.terminate.send(true);
            }
        }
    }
}

pub struct AdapterBridge {
    sessions: Mutex<HashMap<String, Session>>,
    session_changes: watch::Sender<()>,
    requests: SyncMutex<Requests>,
    store: crate::storage::LocalStore,
}

impl AdapterBridge {
    pub fn new(store: crate::storage::LocalStore) -> Self {
        Self {
            sessions: Default::default(),
            session_changes: watch::channel(()).0,
            requests: Default::default(),
            store,
        }
    }
    pub async fn register(
        &self,
        domain: &str,
        session: &str,
        kind: i32,
        endpoint: AdapterEndpoint,
        negotiated_features: &[String],
    ) -> CoreResult<()> {
        let valid = match domain {
            "native" => matches!(
                wire::ClientKind::try_from(kind),
                Ok(wire::ClientKind::Macos)
            ),
            "browser" => kind == wire::ClientKind::Browser as i32,
            _ => false,
        };
        if !valid {
            return Err(CoreError::Protocol(
                "Adapter domain does not match authenticated client.".into(),
            ));
        }
        let mut sessions = self.sessions.lock().await;
        if sessions
            .get(domain)
            .is_some_and(|s| s.id != session && !s.endpoint.requests.is_closed())
        {
            return Err(CoreError::Protocol(
                "An adapter is already connected for this domain.".into(),
            ));
        }
        sessions.insert(
            domain.into(),
            Session {
                id: session.into(),
                endpoint,
                features: negotiated_features.iter().cloned().collect(),
            },
        );
        self.session_changes.send_replace(());
        Ok(())
    }

    pub async fn disconnect(&self, session: &str) {
        self.sessions
            .lock()
            .await
            .retain(|_, value| value.id != session);
        self.session_changes.send_replace(());
        let mut requests = self.requests.lock().expect("adapter request lock poisoned");
        requests
            .pending
            .retain(|_, value| value.identity.session != session);
        requests
            .retired
            .retain(|_, value| value.identity.session != session);
    }

    pub fn is_pending(&self, session: &str, id: &str) -> bool {
        self.requests
            .lock()
            .expect("adapter request lock poisoned")
            .pending
            .get(id)
            .is_some_and(|pending| pending.identity.session == session)
    }

    pub fn has_outstanding_effects(&self, task_id: Uuid) -> bool {
        let requests = self.requests.lock().expect("adapter request lock poisoned");
        requests.pending.values().any(|p| {
            p.identity
                .binding
                .as_ref()
                .is_some_and(|b| b.task_id == task_id)
        }) || requests.retired.values().any(|p| {
            p.identity
                .binding
                .as_ref()
                .is_some_and(|b| b.task_id == task_id)
        })
    }

    pub fn cancelled_before_send(
        &self,
        session: &str,
        id: &str,
    ) -> CoreResult<Option<LateAdapterResult>> {
        let late = {
            let mut requests = self.requests.lock().expect("adapter request lock poisoned");
            let Some(retired) = requests.retired.get_mut(id) else {
                return Ok(None);
            };
            if retired.identity.session != session || retired.replied {
                return Ok(None);
            }
            retired.replied = true;
            let late = LateAdapterResult {
                session: session.into(),
                binding: retired.identity.binding.clone(),
                never_sent: true,
                response: wire::AdapterResult {
                    request_id: id.into(),
                    error: "Cancelled before IPC dispatch".into(),
                    ..Default::default()
                },
            };
            if !retired.expects_ack || retired.acknowledged {
                requests.retired.remove(id);
            }
            late
        };
        if let Some(binding) = &late.binding {
            self.store
                .record_worker_receipt(id, session, binding, "never_sent", &[])?;
        }
        Ok(Some(late))
    }

    pub fn acknowledge_cancel(&self, session: &str, id: &str) -> CoreResult<Option<EffectBinding>> {
        let binding = {
            let mut requests = self.requests.lock().expect("adapter request lock poisoned");
            let retired = requests
                .retired
                .get_mut(id)
                .filter(|retired| {
                    retired.identity.session == session
                        && retired.expects_ack
                        && !retired.acknowledged
                })
                .ok_or_else(|| {
                    CoreError::Protocol("Uncorrelated cancellation acknowledgement".into())
                })?;
            retired.acknowledged = true;
            let binding = retired.identity.binding.clone();
            if retired.replied {
                requests.retired.remove(id);
            }
            binding
        };
        if let Some(binding) = &binding {
            self.store
                .record_worker_receipt(id, session, binding, "cancel_ack", &[])?;
        }
        Ok(binding)
    }

    pub async fn complete(
        &self,
        session: &str,
        response: wire::AdapterResult,
    ) -> CoreResult<Option<LateAdapterResult>> {
        let (binding, sender) = {
            let mut requests = self.requests.lock().expect("adapter request lock poisoned");
            let diagram_frame = requests.pending.get(&response.request_id).map(|pending| &pending.identity)
                .or_else(|| requests.retired.get(&response.request_id).map(|retired| &retired.identity))
                .is_some_and(|identity| identity.session == session && identity.diagram_frame);
            // A correlated diagram observation carries bounded RGB data in
            // base64. Preserve the smaller limits for all other routes.
            let (json_limit, frame_limit) = if diagram_frame {
                let side = usize::from(sage_inference_protocol::MAX_QWEN35_VISUAL_SIDE);
                let json_limit = side * side * 4 + 32 * 1024;
                (json_limit, json_limit + 8 * 1024)
            } else {
                (256 * 1024, 512 * 1024)
            };
            if response.encoded_len() > frame_limit
                || response.json.len() > json_limit
                || response.error.len() > 4096
            {
                return Err(CoreError::Protocol("Adapter response exceeds bounds.".into()));
            }
            if requests
                .pending
                .get(&response.request_id)
                .is_some_and(|pending| pending.identity.session == session)
            {
                let pending = requests
                    .pending
                    .remove(&response.request_id)
                    .expect("checked pending request");
                (pending.identity.binding, Some(pending.sender))
            } else if let Some(retired) = requests.retired.get_mut(&response.request_id)
                && retired.identity.session == session
                && !retired.replied
            {
                retired.replied = true;
                let binding = retired.identity.binding.clone();
                if !retired.expects_ack || retired.acknowledged {
                    requests.retired.remove(&response.request_id);
                }
                (binding, None)
            } else {
                return Err(CoreError::Protocol(
                    "Uncorrelated or mismatched adapter response.".into(),
                ));
            }
        };
        // Persist even normal effect replies before waking their consumer. The
        // consumer can be cancelled immediately after send() succeeds.
        if let Some(binding) = &binding {
            self.store.record_worker_receipt(
                &response.request_id,
                session,
                binding,
                "response",
                &response.encode_to_vec(),
            )?;
        }
        let response = if let Some(sender) = sender {
            match sender.send(response) {
                Ok(()) => return Ok(None),
                Err(response) => response,
            }
        } else {
            response
        };
        Ok(Some(LateAdapterResult {
            session: session.into(),
            binding,
            response,
            never_sent: false,
        }))
    }

    pub async fn session_id(&self, domain: &str) -> Option<String> {
        self.sessions
            .lock()
            .await
            .get(domain)
            .filter(|s| !s.endpoint.requests.is_closed())
            .map(|s| s.id.clone())
    }

    pub async fn available(&self, domain: &str) -> bool {
        self.sessions
            .lock()
            .await
            .get(domain)
            .is_some_and(|s| !s.endpoint.requests.is_closed())
    }

    pub async fn supports_feature(&self, domain: &str, feature: &str) -> bool {
        self.sessions
            .lock()
            .await
            .get(domain)
            .is_some_and(|session| {
                !session.endpoint.requests.is_closed() && session.features.contains(feature)
            })
    }

    pub(crate) async fn wait_for_feature(
        &self,
        domain: &str,
        feature: &str,
        maximum_wait: Duration,
    ) -> bool {
        let mut changes = self.session_changes.subscribe();
        timeout(maximum_wait, async {
            loop {
                if self.supports_feature(domain, feature).await {
                    return;
                }
                if changes.changed().await.is_err() {
                    return;
                }
            }
        })
        .await
        .is_ok()
            && self.supports_feature(domain, feature).await
    }

    pub async fn request(
        &self,
        domain: &str,
        operation: &str,
        payload: Value,
    ) -> CoreResult<Value> {
        self.request_bound(domain, None, operation, payload).await
    }

    pub(crate) async fn request_in_session(
        &self,
        domain: &str,
        session: &str,
        operation: &str,
        payload: Value,
    ) -> CoreResult<Value> {
        self.request_bound(domain, Some(session), operation, payload)
            .await
    }

    async fn request_bound(
        &self,
        domain: &str,
        expected_session: Option<&str>,
        operation: &str,
        mut payload: Value,
    ) -> CoreResult<Value> {
        let (
            session,
            endpoint,
            supports_control,
            supports_text_entry,
            supports_editing,
            supports_window,
            supports_close,
            supports_activation,
            supports_toggle,
            supports_browser_tab,
            supports_inspection,
            supports_application_context,
            supports_conversation_navigation,
        ) = {
            let sessions = self.sessions.lock().await;
            let session = sessions.get(domain).ok_or_else(|| {
                CoreError::ExecutorUnavailable(format!("{domain} adapter is not connected"))
            })?;
            if expected_session.is_some_and(|expected| expected != session.id) {
                return Err(CoreError::ExecutorUnavailable(
                    "Adapter session changed during preparation".into(),
                ));
            }
            if matches!(operation, crate::application_capabilities::READ | crate::application_capabilities::VERIFY)
                && (domain != "native" || !session.features.contains(crate::application_capabilities::FEATURE))
            {
                return Err(crate::application_capabilities::unavailable());
            }
            if operation == crate::screenshot_request::LOCATION
                && (domain != "native" || !session.features.contains(crate::screenshot_request::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The screenshot save folder is unavailable. Specify the folder to search.".into(),
                ));
            }
            if (operation == crate::sage_preferences::READ_WAKE_WORD
                || (operation == "execute" && payload["action"]["type"] == crate::sage_preferences::TOOL))
                && (domain != "native" || !session.features.contains(crate::sage_preferences::NATIVE_FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable("The native app has not negotiated wake-word settings.".into()));
            }
            if (matches!(operation, crate::editor_watch::PREPARE | crate::editor_watch::REFRESH
                    | crate::editor_watch::SAMPLE | crate::editor_watch::FINISH)
                || (operation == "execute" && payload["action"]["type"] == crate::editor_watch::TOOL))
                && (domain != "native" || !session.features.contains(crate::editor_watch::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The native client did not negotiate reviewed editor assistance".into(),
                ));
            }
            if (matches!(operation, crate::browser_form::VERIFY | crate::browser_form::FENCE | crate::browser_form::READBACK)
                || (operation == "execute" && matches!(payload["action"]["type"].as_str(),
                    Some(crate::browser_form::INSPECT | crate::browser_form::FILL))))
                && (domain != "browser" || !session.features.contains(crate::browser_form::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable("The Chrome companion did not negotiate form continuation.".into()));
            }
            if operation == crate::share_reference::OPERATION
                && (domain != "native" || !session.features.contains(crate::share_reference::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The native adapter did not negotiate current-item sharing".into(),
                ));
            }
            if (operation == crate::airdrop::OBSERVE
                || (operation == "execute" && payload["action"]["type"] == "share_with_device"))
                && (domain != "native" || !session.features.contains(crate::airdrop::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The native adapter did not negotiate AirDrop from chat".into(),
                ));
            }
            if operation == crate::screen_formula::READ
                && (domain != "native" || !session.features.contains(crate::screen_formula::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The native adapter does not support current formula reading".into(),
                ));
            }
            if operation == crate::screen_diagram::READ
                && (domain != "native" || !session.features.contains(crate::screen_diagram::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The native adapter does not support diagram observation.".into(),
                ));
            }
            if operation == crate::application_menu::READ
                && (domain != "native" || !session.features.contains(crate::application_menu::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The native adapter does not support passive menu observation.".into(),
                ));
            }
            if (matches!(operation, crate::local_item_open::PREPARE | crate::local_item_open::OBSERVE)
                || (operation == "execute" && payload["action"]["type"] == "open_local_item"))
                && (domain != "native" || !session.features.contains(crate::local_item_open::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The native client did not negotiate local item opening".into(),
                ));
            }
            if (matches!(operation, crate::document_image::PREPARE | crate::document_image::RECHECK | crate::document_image::OBSERVE)
                || (operation == "execute" && payload["action"]["type"] == crate::document_image::TOOL))
                && (domain != "native" || !session.features.contains(crate::document_image::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The native client did not negotiate open-document image insertion.".into(),
                ));
            }
            if (matches!(operation, crate::editor_line_wrap::PREPARE | crate::editor_line_wrap::RECHECK | crate::editor_line_wrap::OBSERVE)
                || (operation == "execute" && payload["action"]["type"] == crate::editor_line_wrap::TOOL))
                && (domain != "native" || !session.features.contains(crate::editor_line_wrap::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable("The native client did not negotiate editor line wrapping.".into()));
            }
            if (matches!(operation, crate::browser_download::READINESS | crate::browser_download::PREPARE
                    | crate::browser_download::RECHECK | crate::browser_download::OBSERVE)
                || (operation == "execute" && payload["action"]["type"] == "watch_browser_download"))
                && (domain != "browser" || !session.features.contains(crate::browser_download::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The Chrome companion did not negotiate download observation".into(),
                ));
            }
            if (operation == crate::download_rename::RECHECK
                || (operation == "execute" && payload["action"]["type"] == crate::download_rename::ACTION))
                && (domain != "browser" || !session.features.contains(crate::browser_download::HISTORY_FEATURE))
            {
                return Err(crate::download_rename::unavailable());
            }
            if operation == crate::browser_download::PREPARE
                && payload["selector"]["kind"] == "latest_matching"
                && !session.features.contains(crate::browser_download::FILTER_FEATURE)
            {
                return Err(CoreError::ExecutorUnavailable(
                    "Update Sage Browser Companion to find downloads by file type.".into(),
                ));
            }
            if (matches!(operation, crate::pdf_navigation::RESOLVE | crate::pdf_navigation::OBSERVE)
                || (operation == "execute" && payload["action"]["type"] == "show_pdf_match"))
                && (domain != "native" || !session.features.contains(crate::pdf_navigation::FEATURE))
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The connected native client did not negotiate PDF navigation".into(),
                ));
            }
            if operation == "execute" && payload["action"]["type"] == "show_pdf_match"
                && payload.get("semantic_passage").is_some()
                && !session.features.contains(crate::pdf_navigation::PASSAGE_FEATURE)
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The connected native client did not negotiate PDF passage search".into(),
                ));
            }
            if operation == "execute"
                && payload["action"]["type"] == "show_pdf_match"
                && payload.get("located_match").is_some()
                && !session
                    .features
                    .contains(crate::pdf_navigation::SCAN_FEATURE)
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The connected native client did not negotiate scanned PDF navigation".into(),
                ));
            }
            (
                session.id.clone(),
                session.endpoint.clone(),
                session.features.contains("application_control_v1"),
                session.features.contains("application_text_entry_v1"),
                session.features.contains("application_editing_v1"),
                session.features.contains("application_window_control_v1"),
                session.features.contains("application_close_v1"),
                session.features.contains("application_activation_v1"),
                session.features.contains("application_toggle_v1"),
                session.features.contains("browser_tab_opening_v2"),
                session.features.contains("application_inspection_v1"),
                session.features.contains(crate::application_context::FEATURE),
                session.features.contains(crate::conversation_navigation::FEATURE),
            )
        };
        if operation == crate::application_context::OPERATION
            && (domain != "native" || !supports_application_context)
        {
            return Err(CoreError::ExecutorUnavailable(
                "The native adapter did not negotiate application_context_v1".into(),
            ));
        }
        if domain == "native"
            && operation == "execute"
            && payload["action"]["type"] == "inspect_application"
            && !supports_inspection
        {
            return Err(CoreError::ExecutorUnavailable(
                "The native adapter did not negotiate application_inspection_v1".into(),
            ));
        }
        if domain == "browser"
            && operation == "execute"
            && payload["action"]["type"] == "open_browser_tab"
            && !supports_browser_tab
        {
            return Err(CoreError::ExecutorUnavailable(
                "The Chrome companion did not negotiate verified new-tab support".into(),
            ));
        }
        if domain == "native"
            && operation == "execute"
            && payload["action"]["type"] == "set_application_control"
            && !supports_control
        {
            return Err(CoreError::ExecutorUnavailable(
                "The connected native client did not negotiate application_control_v1".into(),
            ));
        }
        if domain == "native"
            && (matches!(
                operation,
                "prepare_application_edit"
                    | "refresh_application_edit"
                    | "observe_application_edit"
            ) || (operation == "execute" && payload["action"]["type"] == "edit_application"))
            && !supports_editing
        {
            return Err(CoreError::ExecutorUnavailable(
                "The native adapter did not negotiate application_editing_v1".into(),
            ));
        }
        if domain == "native"
            && operation == "foreground_application_identity"
            && !supports_editing
            && !supports_window
        {
            return Err(CoreError::ExecutorUnavailable(
                "The native client did not negotiate current-application targeting".into(),
            ));
        }
        if domain == "native"
            && (matches!(
                operation,
                "prepare_application_window"
                    | "refresh_application_window"
                    | "observe_application_window"
            ) || (operation == "execute"
                && payload["action"]["type"] == "control_application_window"))
            && !supports_window
        {
            return Err(CoreError::ExecutorUnavailable(
                "The native client did not negotiate application_window_control_v1".into(),
            ));
        }
        if domain == "native"
            && operation == "execute"
            && payload["action"]["type"] == "type_text"
            && !supports_text_entry
        {
            return Err(CoreError::ExecutorUnavailable(
                "The connected native client did not negotiate application_text_entry_v1".into(),
            ));
        }
        if domain == "native"
            && (matches!(
                operation,
                "prepare_application_toggle"
                    | "refresh_application_toggle"
                    | "observe_application_toggle"
            ) || (operation == "execute"
                && payload["action"]["type"] == "set_application_toggle"))
            && !supports_toggle
        {
            return Err(CoreError::ExecutorUnavailable(
                "The native adapter did not negotiate toggle control".into(),
            ));
        }
        if domain == "native"
            && (matches!(
                operation,
                "prepare_application_activation"
                    | "refresh_application_activation"
                    | "observe_application_activation"
            ) || (operation == "execute"
                && payload["action"]["type"] == "activate_application_control"))
            && !supports_activation
        {
            return Err(CoreError::ExecutorUnavailable(
                "The native adapter did not negotiate control activation".into(),
            ));
        }
        if domain == "native"
            && (matches!(operation, "prepare_application_close" | "observe_application_close")
                || (operation == "execute" && payload["action"]["type"] == "close_application"))
            && !supports_close
        {
            return Err(CoreError::ExecutorUnavailable("The native adapter did not negotiate application_close_v1".into()));
        }
        if domain == "native" && (matches!(operation,"prepare_conversation_view"|"check_conversation_view"|"observe_conversation_view")
            || (operation=="execute" && payload["action"]["type"]=="open_conversation")) && !supports_conversation_navigation {
            return Err(CoreError::ExecutorUnavailable("The native client did not negotiate conversation navigation".into()));
        }
        let id = if operation == "probe_control" {
            payload
                .get("probe_lease")
                .and_then(|lease| lease.get("id"))
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
                .map(|value| value.to_string())
                .ok_or_else(|| {
                    CoreError::CapabilityRejected(
                        "Probe request has no valid dispatched lease identity".into(),
                    )
                })?
        } else {
            Uuid::new_v4().to_string()
        };
        let (tx, rx) = oneshot::channel();
        let duration = match operation {
            crate::browser_form::VERIFY | crate::browser_form::FENCE | crate::browser_form::READBACK => Duration::from_secs(4),
            crate::editor_watch::PREPARE | crate::editor_watch::REFRESH | crate::editor_watch::SAMPLE => Duration::from_secs(3),
            crate::editor_watch::FINISH => Duration::from_secs(1),
            "execute" if payload["action"]["type"] == crate::editor_watch::TOOL => Duration::from_secs(3),
            crate::pdf_navigation::RESOLVE | crate::pdf_navigation::OBSERVE => Duration::from_secs(4),
            "execute" if payload["action"]["type"] == "show_pdf_match" => Duration::from_secs(20),
            crate::browser_download::READINESS => Duration::from_secs(2),
            crate::browser_download::PREPARE | crate::browser_download::RECHECK | crate::browser_download::OBSERVE => Duration::from_secs(4),
            "execute" if payload["action"]["type"] == "watch_browser_download" => Duration::from_secs(4),
            crate::download_rename::RECHECK => Duration::from_secs(6),
            "execute" if payload["action"]["type"] == crate::download_rename::ACTION => Duration::from_secs(6),
            crate::local_item_open::PREPARE | crate::local_item_open::OBSERVE => Duration::from_secs(5),
            crate::document_image::PREPARE => Duration::from_secs(60),
            crate::document_image::RECHECK | crate::document_image::OBSERVE => Duration::from_secs(8),
            crate::editor_line_wrap::PREPARE | crate::editor_line_wrap::RECHECK | crate::editor_line_wrap::OBSERVE => Duration::from_secs(8),
            "execute" if payload["action"]["type"] == crate::editor_line_wrap::TOOL => Duration::from_secs(10),
            "execute" if payload["action"]["type"] == crate::document_image::TOOL => Duration::from_secs(20),
            "execute" if payload["action"]["type"] == "open_local_item" => Duration::from_secs(12),
            crate::airdrop::OBSERVE => Duration::from_secs(3),
            "execute" if payload["action"]["type"] == "share_with_device" => Duration::from_secs(300),
            "prepare_conversation_view"|"check_conversation_view"|"observe_conversation_view" => Duration::from_secs(2),
            "execute" if payload["action"]["type"]=="open_conversation" => Duration::from_secs(8),
            crate::application_context::OPERATION => Duration::from_millis(350),
            crate::workspace_capture::NATIVE_READ | crate::workspace_capture::BROWSER_READ => Duration::from_secs(4),
            crate::screen_formula::READ => Duration::from_secs(6),
            crate::screen_diagram::READ => Duration::from_secs(15),
            crate::application_menu::READ => Duration::from_secs(12),
            crate::application_capabilities::READ | crate::application_capabilities::VERIFY => Duration::from_secs(8),
            crate::sage_preferences::READ_WAKE_WORD => Duration::from_secs(2),
            "execute" if payload["action"]["type"] == crate::sage_preferences::TOOL => Duration::from_secs(2),
            "foreground_application_identity"
            | "prepare_application_edit"
            | "refresh_application_edit"
            | "observe_application_edit" => Duration::from_secs(2),
            "prepare_application_window"
            | "refresh_application_window"
            | "observe_application_window" => Duration::from_secs(2),
            "execute" if payload["action"]["type"] == "control_application_window" => {
                Duration::from_secs(2)
            }
            "execute" if payload["action"]["type"] == "edit_application" => Duration::from_secs(2),
            "discover_interface" => Duration::from_secs(3),
            "reference" | crate::share_reference::OPERATION => Duration::from_secs(2),
            _ => Duration::from_secs(30),
        };
        let grant = if operation == "execute" {
            let value = payload
                .as_object_mut()
                .and_then(|p| p.remove("capability"))
                .ok_or_else(|| CoreError::CapabilityRejected("Missing execution grant".into()))?;
            let capability: CapabilityGrant = serde_json::from_value(value)?;
            if capability.worker_session.as_deref() != Some(&session) {
                return Err(CoreError::CapabilityRejected(
                    "Worker session changed before dispatch".into(),
                ));
            }
            Some(crate::capability::grant_to_wire(&capability)?)
        } else {
            None
        };
        let browser_target = payload
            .as_object_mut()
            .and_then(|p| p.remove("browser_target"))
            .map(serde_json::from_value::<crate::browser_target::BrowserTarget>)
            .transpose()?;
        if let Some(target) = &browser_target {
            target.validate()?;
        }
        if domain == "browser"
            && operation == "execute"
            && payload["action"]["type"] != "open_browser_tab"
            && payload["action"]["type"] != "watch_browser_download"
            && payload["action"]["type"] != crate::download_rename::ACTION
            && browser_target.is_none()
        {
            return Err(CoreError::CapabilityRejected(
                "Missing prepared browser target".into(),
            ));
        }
        let application_target = payload
            .as_object_mut()
            .and_then(|p| p.remove("application_target"))
            .map(serde_json::from_value::<crate::application_target::ApplicationTarget>)
            .transpose()?;
        let own_native_execution = operation == "execute"
            && matches!(payload["action"]["type"].as_str(),
                Some("open_conversation" | "share_with_device" | "show_pdf_match" | crate::sage_preferences::TOOL));
        if let Some(target) = &application_target {
            target.validate()?;
            if domain == "native" && target.platform != "macos" {
                return Err(CoreError::CapabilityRejected(
                    "Application platform differs from its authenticated adapter".into(),
                ));
            }
        }
        if domain == "native"
            && matches!(
                operation,
                "execute"
                    | crate::editor_watch::REFRESH
                    | "prepare_application_close"
                    | "observe_application_close"
                    | "observe_application"
                    | crate::local_item_open::OBSERVE
                    | crate::document_image::PREPARE
                    | crate::document_image::RECHECK
                    | crate::document_image::OBSERVE
                    | crate::editor_line_wrap::PREPARE
                    | crate::editor_line_wrap::RECHECK
                    | crate::editor_line_wrap::OBSERVE
                    | "observe_application_control"
                    | "prepare_application_edit"
                    | "refresh_application_edit"
                    | "observe_application_edit"
                    | "prepare_application_text_entry"
                    | "refresh_application_text_entry"
                    | "observe_application_text_entry"
                    | "prepare_application_activation"
                    | "refresh_application_activation"
                    | "observe_application_activation"
                    | "probe_control"
                    | "prepare_application_toggle"
                    | "refresh_application_toggle"
                    | "observe_application_toggle"
            )
            && application_target.is_none()
            && !own_native_execution
        {
            return Err(CoreError::CapabilityRejected(
                "Missing signed application target".into(),
            ));
        }
        let binding = grant
            .as_ref()
            .map(|grant| {
                Ok::<_, CoreError>(EffectBinding {
                    task_id: grant.run_id.parse().map_err(|_| {
                        CoreError::CapabilityRejected("Invalid run identity".into())
                    })?,
                    action_id: grant.action_id.parse().map_err(|_| {
                        CoreError::CapabilityRejected("Invalid action identity".into())
                    })?,
                    action_digest: grant.action_digest.clone(),
                })
            })
            .transpose()?;
        let request = wire::AdapterRequest {
            application_target: application_target.map(|t| t.to_wire()),
            browser_target: browser_target.map(|t| t.to_wire()),
            grant,
            request_id: id.clone(),
            operation: operation.into(),
            json: serde_json::to_string(&payload)?,
            expires_at_unix_ms: Utc::now().timestamp_millis() + duration.as_millis() as i64,
        };
        if request.json.len() > 1024 * 1024 {
            return Err(CoreError::InvalidAction(
                "Adapter payload exceeds one MiB.".into(),
            ));
        }
        // Admission and enqueue contain no await after the pending record is
        // installed. Otherwise cancellation while waiting for channel space
        // leaves a retired request that the IPC writer can never reconcile.
        let permit = endpoint
            .requests
            .try_reserve()
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => {
                    CoreError::Busy("Adapter dispatch queue is full".into())
                }
                mpsc::error::TrySendError::Closed(_) => {
                    CoreError::ExecutorUnavailable("Adapter disconnected".into())
                }
            })?;
        {
            let mut requests = self.requests.lock().expect("adapter request lock poisoned");
            if requests.pending.len() >= 128
                || requests.pending.len() + requests.retired.len() >= 4096
            {
                return Err(CoreError::Busy(
                    "Adapter request capacity reached; finish or reconcile outstanding requests"
                        .into(),
                ));
            }
            requests.pending.insert(
                id.clone(),
                Pending {
                    identity: RequestIdentity {
                        session,
                        binding,
                        expires_at_unix_ms: request.expires_at_unix_ms,
                        diagram_frame: operation == crate::screen_diagram::READ,
                    },
                    endpoint: endpoint.clone(),
                    sender: tx,
                },
            );
        }
        let _pending_guard = PendingGuard {
            requests: &self.requests,
            id: id.clone(),
        };
        permit.send(request);
        let result = timeout(duration, async {
            let response = rx
                .await
                .map_err(|_| CoreError::ExecutorUnavailable("Adapter disconnected".into()))?;
            if operation == "execute" && payload["action"]["type"] == "share_with_device"
                && response.success && response.effect_state != wire::AdapterEffectState::Dispatched as i32
            {
                return Err(CoreError::VerificationFailed("AirDrop reported success without a dispatched handoff".into()));
            }
            if operation == "execute" && payload["action"]["type"] == "open_local_item"
                && response.success && response.effect_state != wire::AdapterEffectState::Dispatched as i32
            {
                return Err(CoreError::VerificationFailed("The native client did not confirm a local item dispatch".into()));
            }
            if operation == "execute" && payload["action"]["type"] == crate::document_image::TOOL
                && response.success && response.effect_state != wire::AdapterEffectState::Dispatched as i32
            {
                return Err(CoreError::VerificationFailed("The native client did not confirm image dispatch.".into()));
            }
            if operation == "execute" && payload["action"]["type"] == crate::editor_line_wrap::TOOL
                && response.success && response.effect_state != wire::AdapterEffectState::Dispatched as i32
            {
                return Err(CoreError::VerificationFailed("The native client did not confirm the reviewed wrapping dispatch.".into()));
            }
            if operation == "execute"
                && matches!(payload["action"]["type"].as_str(), Some("watch_browser_download" | crate::download_rename::ACTION))
                && response.success && response.effect_state != wire::AdapterEffectState::NotDispatched as i32
            {
                return Err(CoreError::VerificationFailed("Chrome did not confirm a read-only download observation".into()));
            }
            if operation == "execute" && payload["action"]["type"] == "show_pdf_match"
                && response.success && response.effect_state != wire::AdapterEffectState::Dispatched as i32
            {
                return Err(CoreError::VerificationFailed("The native client did not confirm PDF display dispatch".into()));
            }
            if operation == crate::application_menu::READ && response.success
                && response.effect_state != wire::AdapterEffectState::NotDispatched as i32
            {
                return Err(CoreError::VerificationFailed(
                    "The native adapter did not confirm a read-only menu observation.".into(),
                ));
            }
            if !response.success {
                return Err(CoreError::ExecutionFailed(
                    crate::redaction::redact_for_persistence(&response.error),
                ));
            }
            let mut value: Value = serde_json::from_str(&response.json)?;
            if domain == "native"
                && operation == "application_identity"
                && value.get("resolution").is_some()
            {
                // This exact, authenticated negative lookup is not a prepared
                // execution target. Every other identity response is validated
                // below, including malformed or contradictory negative replies.
                if payload["allow_missing"] == true
                    && value == json!({"resolution":"not_found"})
                    && response.application_target.is_none()
                    && response.observed_process_id == 0
                {
                    return Ok(value);
                }
                return Err(CoreError::VerificationFailed(
                    "Invalid negative application lookup".into(),
                ));
            }
            if domain == "native"
                && matches!(
                    operation,
                    "application_identity"
                        | crate::editor_watch::PREPARE
                        | crate::workspace_capture::NATIVE_READ
                        | crate::application_menu::READ
                        | crate::local_item_open::PREPARE
                        | crate::local_item_open::OBSERVE
                        | crate::document_image::PREPARE
                        | crate::document_image::RECHECK
                        | crate::document_image::OBSERVE
                        | crate::editor_line_wrap::PREPARE
                        | crate::editor_line_wrap::RECHECK
                        | crate::editor_line_wrap::OBSERVE
                        | "prepare_application_close"
                        | "observe_application_close"
                        | "foreground_application_identity"
                        | "prepare_application_edit"
                        | "refresh_application_edit"
                        | "observe_application_edit"
                        | "prepare_application_window"
                        | "refresh_application_window"
                        | "observe_application_window"
                        | "observe_application"
                        | "observe_application_control"
                        | "prepare_application_text_entry"
                        | "refresh_application_text_entry"
                        | "observe_application_text_entry"
                        | "prepare_application_activation"
                        | "refresh_application_activation"
                        | "observe_application_activation"
                        | "prepare_application_toggle"
                        | "refresh_application_toggle"
                        | "observe_application_toggle"
                        | "discover_interface"
                        | "probe_control"
                        | "execute"
                )
                && !own_native_execution
            {
                let target = crate::application_target::ApplicationTarget::from_wire(
                    response.application_target.as_ref().ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Adapter omitted typed signed identity".into(),
                        )
                    })?,
                )?;
                let object = value
                    .as_object_mut()
                    .ok_or_else(|| CoreError::Protocol("Invalid native result schema".into()))?;
                if target.platform != "macos" {
                    return Err(CoreError::VerificationFailed(
                        "Native identity belongs to another platform".into(),
                    ));
                }
                // The typed response owns identity; unchecked JSON cannot override it.
                object.insert("application_target".into(), serde_json::to_value(target)?);
                object.insert(
                    "observed_process_id".into(),
                    json!(response.observed_process_id),
                );
            }
            Ok::<Value, CoreError>(value)
        })
        .await
        .map_err(|_| CoreError::Timeout("Adapter request expired; no automatic retry.".into()));
        result?
    }

    /// Capture a bounded foreground reference only after the request was
    /// classified as explicitly referential. Adapter results are one-shot,
    /// untrusted planning data and are never cached as authority.
    pub async fn reference(
        &self,
        include_page_text: bool,
        reference_kind: &'static str,
        highlight_query: Option<&str>,
    ) -> Vec<ContextObservation> {
        self.reference_with_browser(include_page_text, reference_kind, highlight_query, true).await
    }

    pub(crate) async fn local_reference(&self, reference_kind: &'static str) -> Vec<ContextObservation> {
        self.reference_with_browser(false, reference_kind, None, false).await
    }

    async fn reference_with_browser(
        &self,
        include_page_text: bool,
        reference_kind: &'static str,
        highlight_query: Option<&str>,
        allow_browser: bool,
    ) -> Vec<ContextObservation> {
        let mut native_payload = json!({
            "include_page_text": include_page_text,
            "reference_kind": reference_kind,
        });
        if let Some(query) = highlight_query {
            native_payload["highlight_query"] = json!(query);
        }
        let native = ContextObservation {
            source: "native".into(),
            observed_at_unix_ms: Utc::now().timestamp_millis(),
            state: self
                .request("native", "reference", native_payload.clone())
                .await
                .unwrap_or_else(|_| json!({"available":false})),
        };
        // The native adapter is the authority for foreground-app exclusions.
        // Do not ask the paired browser for page text when that decision is
        // unavailable or explicitly excludes this app.
        let active_application = native
            .state
            .get("active_application")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|application| !application.trim().is_empty());
        let excluded = native
            .state
            .get("screen_observation_excluded")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        let is_browser = native
            .state
            .get("active_application")
            .and_then(serde_json::Value::as_str)
            .is_some_and(crate::context::is_browser_application);
        if !allow_browser && is_browser {
            return vec![ContextObservation {
                state: json!({"available": false, "reason": "Select a local document for this request."}),
                ..native
            }];
        }
        if !allow_browser || excluded || !active_application || !is_browser {
            return vec![native];
        }
        // One native accessibility outline already grounds this request. Clear
        // an older page hint rather than drawing a second competing outline.
        let mut browser_payload = native_payload;
        if native.state["visual_guidance"]["status"] == "shown"
            && let Some(payload) = browser_payload.as_object_mut()
        {
            payload.remove("highlight_query");
            payload.insert("clear_highlight".into(), json!(true));
        }
        let browser = ContextObservation {
            source: "browser".into(),
            observed_at_unix_ms: Utc::now().timestamp_millis(),
            state: self
                .request("browser", "reference", browser_payload)
                .await
                .unwrap_or_else(|_| json!({"available":false})),
        };
        vec![native, browser]
    }

    pub async fn observe_condition(
        &self,
        condition: &Condition,
        application: Option<&str>,
    ) -> CoreResult<Evidence> {
        let domain = match condition {
            Condition::UrlEquals { .. } => "browser",
            Condition::BrowserControlValue { .. }
            | Condition::BrowserFieldValue { .. }
            | Condition::BrowserElementVisibility { .. }
            | Condition::BrowserSelectValue { .. } => "browser",
            Condition::ElementPresent { selector } if selector.browser_selector.is_some() => {
                "browser"
            }
            _ => "native",
        };
        let mut payload = json!({"condition":condition,"application":application});
        if let Condition::BrowserControlValue { target, .. }
        | Condition::BrowserFieldValue { target, .. }
        | Condition::BrowserElementVisibility { target, .. }
        | Condition::BrowserSelectValue { target, .. } = condition
        {
            payload["browser_target"] = serde_json::to_value(target)?;
        }
        let value = self.request(domain, "observe", payload).await?;
        match condition {
            Condition::ApplicationRunning { application } => Ok(Evidence::ApplicationState {
                application: application.clone(),
                running: required_bool(&value, "running")?,
            }),
            Condition::UrlEquals { .. } => Ok(Evidence::BrowserState {
                url: value["url"]
                    .as_str()
                    .ok_or_else(|| {
                        CoreError::VerificationFailed("Browser omitted observed URL".into())
                    })?
                    .into(),
            }),
            Condition::ElementPresent { selector } => Ok(Evidence::ElementState {
                description: format!("{selector:?}"),
                present: required_bool(&value, "present")?,
            }),
            Condition::BrowserControlValue { selector, .. } => {
                let target: crate::browser_target::BrowserTarget =
                    serde_json::from_value(value["browser_target"].clone())?;
                target.validate()?;
                Ok(Evidence::BrowserControlValue {
                    target,
                    selector: selector.clone(),
                    value: required_bool(&value, "value")?,
                })
            }
            Condition::BrowserFieldValue { selector, .. } => {
                let target: crate::browser_target::BrowserTarget =
                    serde_json::from_value(value["browser_target"].clone())?;
                target.validate()?;
                let value_sha256 = value["value_sha256"]
                    .as_str()
                    .filter(|digest| crate::features::valid_lower_hex_digest(digest))
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Browser field readback omitted a valid value digest".into(),
                        )
                    })?
                    .to_owned();
                Ok(Evidence::BrowserFieldValue {
                    target,
                    selector: selector.clone(),
                    value_sha256,
                })
            }
            Condition::BrowserElementVisibility { selector, .. } => {
                let target: crate::browser_target::BrowserTarget =
                    serde_json::from_value(value["browser_target"].clone())?;
                target.validate()?;
                Ok(Evidence::BrowserElementVisibility {
                    target,
                    selector: selector.clone(),
                    visible: required_bool(&value, "visible")?,
                })
            }
            Condition::BrowserSelectValue { selector, .. } => {
                let target: crate::browser_target::BrowserTarget =
                    serde_json::from_value(value["browser_target"].clone())?;
                target.validate()?;
                let option_sha256 = value["option_sha256"]
                    .as_str()
                    .filter(|digest| crate::features::valid_lower_hex_digest(digest))
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Browser dropdown readback omitted a valid option digest".into(),
                        )
                    })?
                    .to_owned();
                Ok(Evidence::BrowserSelectValue {
                    target,
                    selector: selector.clone(),
                    option_sha256,
                })
            }
            _ => Err(CoreError::VerificationFailed(
                "Unsupported adapter observation".into(),
            )),
        }
    }
}

fn required_bool(value: &Value, key: &str) -> CoreResult<bool> {
    value[key]
        .as_bool()
        .ok_or_else(|| CoreError::VerificationFailed(format!("Adapter omitted {key}")))
}

#[async_trait]
impl PlatformController for AdapterBridge {
    async fn execute_native(
        &self,
        proposal: &ActionProposal,
        capability: &CapabilityGrant,
    ) -> CoreResult<ExecutionReceipt> {
        if capability.domain != ExecutionDomain::Native
            || capability.expires_at <= Utc::now()
            || capability.revoked
            || capability.remaining_uses != 0
        {
            return Err(CoreError::CapabilityRejected(
                "Invalid consumed native grant".into(),
            ));
        }
        if capability.task_id != proposal.task_id || capability.action_id != proposal.id {
            return Err(CoreError::CapabilityRejected(
                "Native grant belongs to another action".into(),
            ));
        }
        if matches!(proposal.action,Action::OpenConversation { .. }) {
            return crate::conversation_navigation::execute(&self.store,self,proposal,capability).await;
        }
        if matches!(proposal.action, Action::FindApplicationCapabilities { .. }) {
            return crate::application_capabilities::execute(self, &self.store, proposal, capability).await;
        }
        if matches!(proposal.action, Action::OpenLocalItem { .. }) {
            return crate::local_item_open::execute(self, proposal, capability).await;
        }
        if matches!(proposal.action, Action::InsertDocumentImage { .. }) {
            return crate::document_image::execute(self, proposal, capability).await;
        }
        if matches!(proposal.action, Action::SetEditorLineWrap { .. }) {
            return crate::editor_line_wrap::execute(self, proposal, capability).await;
        }
        if matches!(proposal.action, Action::ShowPdfMatch { .. }) {
            return crate::pdf_navigation::execute(self, proposal, capability, None).await;
        }
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        if matches!(proposal.action, Action::OpenBrowserTab { .. })
            && proposal.metadata.get("application_browser_session")
                != capability.worker_session.as_ref()
        {
            return Err(CoreError::CapabilityRejected(
                "Native browser session changed".into(),
            ));
        }
        if capability.worker_session != self.session_id("native").await {
            return Err(CoreError::CapabilityRejected(
                "Native worker session changed".into(),
            ));
        }
        let mut payload = json!({
            "action":proposal.action,
            "capability":capability,
            "application_target":target,
        });
        if matches!(proposal.action, Action::CloseApplication { .. }) {
            payload["application_close_anchor"] = serde_json::to_value(
                crate::application_target::ApplicationCloseAnchor::from_proposal(proposal)?)?;
            if proposal.metadata.get("application_close_session") != capability.worker_session.as_ref() {
                return Err(CoreError::CapabilityRejected("Native close session changed".into()));
            }
        }
        if matches!(proposal.action, Action::ControlApplicationWindow { .. }) {
            payload["application_window_anchor"] = serde_json::to_value(
                crate::application_window::WindowAnchor::from_proposal(proposal)?,
            )?;
            if proposal.metadata.get("application_window_session")
                != capability.worker_session.as_ref()
            {
                return Err(CoreError::CapabilityRejected(
                    "Native window session changed".into(),
                ));
            }
        }
        if matches!(proposal.action, Action::EditApplication { .. }) {
            payload["application_edit_anchor"] = serde_json::to_value(
                crate::application_edit::EditingAnchor::from_proposal(proposal)?,
            )?;
            if proposal.metadata.get("application_edit_session")
                != capability.worker_session.as_ref()
            {
                return Err(CoreError::CapabilityRejected(
                    "Native editing session changed".into(),
                ));
            }
        }
        if matches!(
            &proposal.action,
            crate::domain::Action::SetApplicationControl { .. }
        ) {
            let metadata = payload.as_object_mut().expect("constructed as an object");
            metadata.insert(
                "application_control_anchor".into(),
                serde_json::from_str(
                    proposal
                        .metadata
                        .get("application_control_anchor")
                        .ok_or_else(|| {
                            CoreError::CapabilityRejected(
                                "Prepared semantic control anchor is missing".into(),
                            )
                        })?,
                )?,
            );
            let fingerprint = proposal
                .metadata
                .get("application_interface_fingerprint")
                .ok_or_else(|| {
                    CoreError::CapabilityRejected(
                        "Prepared application interface fingerprint is missing".into(),
                    )
                })?;
            metadata.insert(
                "application_interface_fingerprint".into(),
                json!(fingerprint),
            );
        }
        if matches!(&proposal.action, crate::domain::Action::TypeText { .. }) {
            let anchor: crate::application_target::ApplicationTextEntryAnchor =
                serde_json::from_str(
                    proposal
                        .metadata
                        .get("application_text_entry_anchor")
                        .ok_or_else(|| {
                            CoreError::CapabilityRejected(
                                "Prepared focused text-field binding is missing".into(),
                            )
                        })?,
                )?;
            anchor.validate()?;
            payload["application_text_entry_anchor"] = serde_json::to_value(anchor)?;
            let session = proposal
                .metadata
                .get("application_text_entry_session")
                .ok_or_else(|| {
                    CoreError::CapabilityRejected("Native text-entry session is missing".into())
                })?;
            if capability.worker_session.as_deref() != Some(session.as_str()) {
                return Err(CoreError::CapabilityRejected(
                    "Native text-entry session changed".into(),
                ));
            }
        }
        if matches!(proposal.action, Action::ActivateApplicationControl { .. }) {
            payload["application_activation_anchor"] = serde_json::to_value(
                crate::application_target::ApplicationActivationAnchor::from_proposal(proposal)?,
            )?;
            let session = proposal
                .metadata
                .get("application_activation_session")
                .ok_or_else(|| {
                    CoreError::CapabilityRejected("Native activation session is missing".into())
                })?;
            if capability.worker_session.as_deref() != Some(session.as_str()) {
                return Err(CoreError::CapabilityRejected(
                    "Native activation session changed".into(),
                ));
            }
        }
        if matches!(proposal.action, Action::SetApplicationToggle { .. }) {
            payload["application_toggle_anchor"] = serde_json::to_value(
                crate::application_target::ApplicationToggleAnchor::from_proposal(proposal)?,
            )?;
            let session = proposal
                .metadata
                .get("application_toggle_session")
                .ok_or_else(|| {
                    CoreError::CapabilityRejected("Native toggle session is missing".into())
                })?;
            if capability.worker_session.as_deref() != Some(session.as_str()) {
                return Err(CoreError::CapabilityRejected(
                    "Native toggle session changed".into(),
                ));
            }
        }
        let data = self.request("native", "execute", payload).await?;
        if let Action::OpenUserFolder { folder, .. } = &proposal.action {
            let expected_folder = format!("{folder:?}").to_ascii_lowercase();
            if data["folder_open_dispatched"] != true || data["folder"] != expected_folder {
                return Err(CoreError::VerificationFailed(
                    "The adapter did not dispatch the requested standard folder".into(),
                ));
            }
        }
        if matches!(proposal.action, Action::InspectApplication { .. }) {
            let observation = &data["observation"];
            if observation["active_application"] != target.identifier
                || observation["available"] != true
                || serde_json::to_vec(observation)?.len() > 32 * 1024
                || !observation["visible_controls"]
                    .as_array()
                    .is_some_and(|controls| controls.len() <= 128)
            {
                return Err(CoreError::VerificationFailed(
                    "The application snapshot is missing, oversized or belongs to another app"
                        .into(),
                ));
            }
        }
        Ok(ExecutionReceipt {
            executor: "native-platform-adapter".into(),
            summary: proposal.action.redacted_summary(),
            transient_data: data,
            rollback: None,
        })
    }
}

pub struct BrowserExecutor(pub Arc<AdapterBridge>);
#[async_trait]
impl Executor for BrowserExecutor {
    fn name(&self) -> &'static str {
        "paired-browser-session"
    }
    fn domain(&self) -> ExecutionDomain {
        ExecutionDomain::Browser
    }
    async fn execute(
        &self,
        action: &CompiledAction,
        _implementation: &ImplementationCandidate,
        capability: &CapabilityGrant,
    ) -> CoreResult<ExecutionReceipt> {
        if capability.domain != ExecutionDomain::Browser
            || capability.task_id != action.proposal.task_id
            || capability.action_id != action.proposal.id
            || capability.expires_at <= Utc::now()
            || capability.revoked
            || capability.remaining_uses != 0
        {
            return Err(CoreError::CapabilityRejected(
                "Invalid consumed browser grant".into(),
            ));
        }
        if capability.worker_session != self.0.session_id("browser").await {
            return Err(CoreError::CapabilityRejected(
                "Browser worker session changed".into(),
            ));
        }
        if matches!(action.proposal.action, Action::WatchBrowserDownload { .. }) {
            return crate::browser_download::execute(&self.0, &action.proposal, capability).await;
        }
        let is_tab_open = matches!(action.proposal.action, Action::OpenBrowserTab { .. });
        if is_tab_open
            && action.proposal.metadata.get("browser_open_session")
                != self.0.session_id("browser").await.as_ref()
        {
            return Err(CoreError::CapabilityRejected(
                "Chrome companion session changed during approval".into(),
            ));
        }
        if is_tab_open
            && action.proposal.metadata.get("browser_open_native_session")
                != self.0.session_id("native").await.as_ref()
        {
            return Err(CoreError::CapabilityRejected(
                "Native signed-application session changed during approval".into(),
            ));
        }
        let mut payload = if is_tab_open {
            json!({"action":action.proposal.action,"capability":capability})
        } else {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(action.proposal.metadata.get("browser_target").ok_or_else(
                    || CoreError::CapabilityRejected("Browser target was not prepared".into()),
                )?)?;
            target.validate()?;
            json!({
                "action": action.proposal.action,
                "capability": capability,
                "browser_target": target,
            })
        };
        if let Some(url) = action.proposal.metadata.get("browser_link_url") {
            payload["browser_link_url"] = json!(url);
        }
        if matches!(action.proposal.action, Action::SearchBrowserPage { .. }) {
            payload["browser_search_url"] =
                json!(crate::browser_target::search_destination(&action.proposal)?);
        }
        if let Some(start_y) = action.proposal.metadata.get("browser_scroll_start_y") {
            payload["browser_scroll_start_y"] = json!(start_y);
        }
        if let Some(before) = action.proposal.metadata.get("browser_tab_control_before") {
            payload["browser_tab_control_before"] = serde_json::from_str(before)?;
        }
        if matches!(
            action.proposal.action,
            Action::ActivateBrowserControl { .. }
        ) {
            payload["browser_activation_anchor"] = serde_json::to_value(
                crate::browser_target::BrowserActivationAnchor::from_proposal(&action.proposal)?,
            )?;
        }
        let data = if crate::browser_form::is_form(&action.proposal.action) {
            self.0.request_in_session("browser", crate::browser_form::session(&action.proposal)?, "execute", payload).await?
        } else {
            self.0.request("browser", "execute", payload).await?
        };
        Ok(ExecutionReceipt {
            executor: self.name().into(),
            summary: action.proposal.action.redacted_summary(),
            transient_data: data,
            rollback: None,
        })
    }
}

pub struct PlatformObserver(pub Arc<AdapterBridge>);
#[async_trait]
impl Observer for PlatformObserver {
    async fn observe(
        &self,
        proposal: &ActionProposal,
        receipt: &ExecutionReceipt,
    ) -> CoreResult<Observation> {
        if matches!(proposal.action,Action::OpenConversation { .. }) {
            return crate::conversation_navigation::observe(&self.0.store,&self.0,proposal,receipt).await;
        }
        if matches!(proposal.action, Action::SaveWorkSession { .. }) {
            return crate::workspace_capture::observe(&self.0, proposal, receipt).await;
        }
        if matches!(proposal.action, Action::InspectFileActivity { .. }) {
            return crate::file_activity::observe(&self.0.store, proposal, receipt).await;
        }
        if matches!(proposal.action, Action::InspectStoredData {}) {
            return crate::stored_data::observe(&self.0.store, receipt).await;
        }
        if matches!(proposal.action, Action::FindApplicationCapabilities { .. }) {
            return crate::application_capabilities::observe(&self.0, &self.0.store, proposal, receipt).await;
        }
        if matches!(proposal.action, Action::OpenLocalItem { .. }) {
            return crate::local_item_open::observe(&self.0, proposal, receipt).await;
        }
        if matches!(proposal.action, Action::InsertDocumentImage { .. }) {
            return crate::document_image::observe(&self.0, proposal, receipt).await;
        }
        if matches!(proposal.action, Action::SetEditorLineWrap { .. }) {
            return crate::editor_line_wrap::observe(&self.0, proposal, receipt).await;
        }
        if matches!(proposal.action, Action::WatchBrowserDownload { .. }) {
            return crate::browser_download::observe(&self.0, proposal, receipt).await;
        }
        if crate::browser_form::is_form(&proposal.action) {
            return crate::browser_form::observe(&self.0, proposal, receipt).await;
        }
        if crate::folder_organization::uses_download_history(proposal) {
            let evidence = crate::folder_organization::observe(proposal, receipt, Some(&self.0)).await?;
            return Ok(Observation {
                observed_at: Utc::now(),
                provenance: Provenance::external(ProvenanceSource::Browser, "chrome-download-history"),
                summary: "Verified Chrome completion times and current local file evidence".into(),
                evidence: vec![evidence],
            });
        }
        if matches!(proposal.action, Action::ShowPdfMatch { .. }) {
            return crate::pdf_navigation::observe(&self.0, proposal, receipt).await;
        }
        if let ExpectedOutcome::ApplicationWindowChanged { target, anchor } =
            &proposal.expected_outcome
        {
            let session = proposal
                .metadata
                .get("application_window_session")
                .ok_or_else(|| CoreError::VerificationFailed("Window session is missing".into()))?;
            let value = self
                .0
                .request_in_session(
                    "native",
                    session,
                    "observe_application_window",
                    json!({"application_target":target,"anchor":anchor}),
                )
                .await?;
            let observed: crate::application_target::ApplicationTarget =
                serde_json::from_value(value["application_target"].clone())?;
            let process_id = value["observed_process_id"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .ok_or_else(|| CoreError::VerificationFailed("Window process is missing".into()))?;
            let binding_id: Uuid = serde_json::from_value(value["binding_id"].clone())?;
            let window_id = value["window_id"]
                .as_str()
                .ok_or_else(|| CoreError::VerificationFailed("Window identity is missing".into()))?
                .to_owned();
            let state: crate::application_window::WindowState =
                serde_json::from_value(value["state"].clone())?;
            if observed != *target
                || process_id != anchor.process_id
                || binding_id != anchor.binding_id
                || window_id != anchor.window_id
                || !anchor.confirms(&state)
            {
                return Err(CoreError::VerificationFailed(
                    "The window change did not match its fresh readback".into(),
                ));
            }
            return Ok(Observation {
                observed_at: Utc::now(),
                provenance: Provenance::external(
                    ProvenanceSource::OperatingSystem,
                    "native_window_state",
                ),
                summary: format!("Verified {}", anchor.operation.label()),
                evidence: vec![Evidence::ApplicationWindowState {
                    target: observed,
                    process_id,
                    binding_id,
                    window_id,
                    state,
                }],
            });
        }
        if let ExpectedOutcome::ApplicationEdited { target, anchor } = &proposal.expected_outcome {
            let session = proposal
                .metadata
                .get("application_edit_session")
                .ok_or_else(|| {
                    CoreError::VerificationFailed("Native editing session is missing".into())
                })?;
            let value = self
                .0
                .request_in_session(
                    "native",
                    session,
                    "observe_application_edit",
                    json!({"application_target":target,"anchor":anchor}),
                )
                .await?;
            let observed: crate::application_target::ApplicationTarget =
                serde_json::from_value(value["application_target"].clone())?;
            let process_id = value["observed_process_id"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .ok_or_else(|| {
                    CoreError::VerificationFailed("Native editing process is missing".into())
                })?;
            let binding_id: uuid::Uuid = serde_json::from_value(value["binding_id"].clone())?;
            let state: crate::application_edit::EditingState =
                serde_json::from_value(value["state"].clone())?;
            if observed != *target
                || process_id != anchor.process_id
                || binding_id != anchor.binding_id
                || !anchor.confirms(&state)
            {
                return Err(CoreError::VerificationFailed(
                    "The native edit did not match its independent readback".into(),
                ));
            }
            return Ok(Observation {
                observed_at: Utc::now(),
                provenance: Provenance::external(
                    ProvenanceSource::OperatingSystem,
                    "native_standard_editing",
                ),
                summary: format!("Verified {}", anchor.operation.label()),
                evidence: vec![Evidence::ApplicationEdited {
                    target: observed,
                    process_id,
                    binding_id,
                    operation: anchor.operation,
                    state,
                }],
            });
        }
        if matches!(proposal.action, Action::InspectBrowserPage {}) {
            use sha2::{Digest, Sha256};
            let expected: crate::browser_target::BrowserTarget =
                serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(
                    || CoreError::VerificationFailed("Browser inspection target is missing".into()),
                )?)?;
            expected.validate()?;
            let current: crate::browser_target::BrowserTarget =
                serde_json::from_value(self.0.request("browser", "binding", json!({})).await?)?;
            current.validate()?;
            let receipt_target: crate::browser_target::BrowserTarget =
                serde_json::from_value(receipt.transient_data["browser_target"].clone())?;
            let snapshot = &receipt.transient_data["observation"];
            let bytes = serde_json::to_vec(snapshot)?;
            if current != expected
                || receipt_target != current
                || snapshot["url"] != current.url
                || bytes.len() > 32 * 1024
                || !snapshot["visible_controls"]
                    .as_array()
                    .is_some_and(|controls| controls.len() <= 128)
            {
                return Err(CoreError::VerificationFailed(
                    "The paired page changed or its inspection snapshot is invalid".into(),
                ));
            }
            return Ok(Observation {
                observed_at: Utc::now(),
                provenance: Provenance::external(
                    ProvenanceSource::Browser,
                    "paired_page_inspection",
                ),
                summary: format!("Read the active paired page at {}", current.url),
                evidence: vec![Evidence::BrowserInspection {
                    target: current,
                    snapshot_sha256: format!("{:x}", Sha256::digest(bytes)),
                }],
            });
        }
        if let Action::OpenBrowserTab {
            url, new_window, ..
        } = &proposal.action
        {
            let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
            let binding_id = receipt.transient_data["binding_id"]
                .as_str()
                .filter(|id| uuid::Uuid::parse_str(id).is_ok_and(|id| id.get_version_num() == 4))
                .ok_or_else(|| {
                    CoreError::VerificationFailed("The browser opening receipt is missing".into())
                })?;
            let browser_session =
                proposal
                    .metadata
                    .get("browser_open_session")
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "The Chrome companion session is missing".into(),
                        )
                    })?;
            let value = self
                .0
                .request_in_session(
                    "browser",
                    browser_session,
                    "observe_open_tab",
                    json!({"binding_id":binding_id,"url":url,"new_window":new_window}),
                )
                .await?;
            let native_session = proposal
                .metadata
                .get("browser_open_native_session")
                .ok_or_else(|| {
                    CoreError::VerificationFailed("The native identity session is missing".into())
                })?;
            let identity = self
                .0
                .request_in_session(
                    "native",
                    native_session,
                    "observe_application",
                    json!({"application_target":target}),
                )
                .await?;
            let observed: crate::application_target::ApplicationTarget =
                serde_json::from_value(identity["application_target"].clone())?;
            let process_id = identity["observed_process_id"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 0)
                .ok_or_else(|| {
                    CoreError::VerificationFailed("The browser process is missing".into())
                })?;
            let observed_url = value["url"]
                .as_str()
                .ok_or_else(|| {
                    CoreError::VerificationFailed("The new tab address is missing".into())
                })?
                .to_owned();
            let tab_id = value["tab_id"]
                .as_u64()
                .filter(|id| *id > 0)
                .ok_or_else(|| {
                    CoreError::VerificationFailed("Chrome omitted the created tab identity".into())
                })?;
            let observed_window_id = value["window_id"].as_u64().filter(|id| *id > 0);
            if observed != target
                || value["binding_id"] != binding_id
                || value["new_tab"] != true
                || value["tab_id"] != tab_id
                || value["new_window"] != *new_window
                || (*new_window && observed_window_id.is_none())
                || !crate::browser_launch::matches_destination(url, &observed_url)
            {
                return Err(CoreError::VerificationFailed(
                    "A new browser tab at the requested address was not independently observed"
                        .into(),
                ));
            }
            return Ok(Observation {
                observed_at: Utc::now(),
                provenance: Provenance::external(
                    ProvenanceSource::OperatingSystem,
                    "native_browser_tab",
                ),
                summary: format!(
                    "Verified a new {} at {observed_url}; website rendering is separate",
                    if *new_window { "Chrome window" } else { "tab" }
                ),
                evidence: vec![Evidence::OpenedBrowserTab {
                    target: observed,
                    process_id,
                    requested_url: url.clone(),
                    observed_url,
                    binding_id: binding_id.into(),
                    new_tab: true,
                    new_window: *new_window,
                    window_id: observed_window_id.unwrap_or(0),
                    dispatch_ms: receipt.transient_data["dispatch_ms"].as_u64().unwrap_or(0),
                    navigation_verified_ms: value["navigation_verified_ms"].as_u64().ok_or_else(
                        || {
                            CoreError::VerificationFailed(
                                "Chrome omitted tab-address readback timing".into(),
                            )
                        },
                    )?,
                }],
            });
        }
        if matches!(proposal.action, Action::CloseApplication { .. }) {
            let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
            let anchor = crate::application_target::ApplicationCloseAnchor::from_proposal(proposal)?;
            let session = proposal.metadata.get("application_close_session").ok_or_else(||
                CoreError::VerificationFailed("Close session is unavailable".into()))?;
            let observed = self.0.request_in_session("native", session, "observe_application_close",
                json!({"application_target":target,"anchor":anchor})).await?;
            let observed_target: crate::application_target::ApplicationTarget =
                serde_json::from_value(observed["application_target"].clone())?;
            if observed_target != target || observed["closed"] != true
                || observed["observed_process_id"].as_u64() != Some(u64::from(anchor.process_id))
                || observed["binding_id"].as_str() != Some(anchor.binding_id.to_string().as_str())
            {
                return Err(CoreError::VerificationFailed("The approved application did not exit".into()));
            }
            return Ok(Observation {
                observed_at:Utc::now(),
                provenance:Provenance::external(ProvenanceSource::OperatingSystem,"application_close"),
                summary:"Independently observed the approved process exited and no replacement app is running".into(),
                evidence:vec![Evidence::ClosedApplication {target,process_id:anchor.process_id,binding_id:anchor.binding_id}],
            });
        }
        if matches!(
            proposal.action,
            Action::OpenApplication { .. }
                | Action::OpenUserFolder { .. }
                | Action::InspectApplication { .. }
        ) {
            let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
            let mut payload = json!({"application_target":target});
            if let Action::OpenUserFolder { folder, .. } = &proposal.action {
                payload["user_folder"] = serde_json::to_value(folder)?;
            }
            let value = self
                .0
                .request(
                    "native",
                    "observe_application",
                    payload,
                )
                .await?;
            let observed: crate::application_target::ApplicationTarget =
                serde_json::from_value(value["application_target"].clone())?;
            let process_id = value["observed_process_id"]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0)
                .ok_or_else(|| {
                    CoreError::VerificationFailed("Signed application is not running".into())
                })?;
            if observed != target {
                return Err(CoreError::VerificationFailed(
                    "Application changed after approval".into(),
                ));
            }
            if let Action::OpenUserFolder { folder, .. } = &proposal.action {
                let digest = value["folder_url_sha256"].as_str().filter(|digest|
                    crate::features::valid_lower_hex_digest(digest));
                if value["folder"] != serde_json::to_value(folder)? || digest.is_none()
                    || receipt.transient_data["observed_process_id"].as_u64() != Some(u64::from(process_id))
                {
                    return Err(CoreError::VerificationFailed(
                        "A fresh observation did not confirm the requested folder in the same Finder process".into(),
                    ));
                }
                return Ok(Observation {
                    observed_at: Utc::now(),
                    provenance: Provenance::external(ProvenanceSource::OperatingSystem, "finder_folder_window"),
                    summary: format!("Observed the {folder:?} folder in a visible signed Finder window"),
                    evidence: vec![Evidence::OpenedUserFolder { target:observed,process_id,folder:*folder,
                        folder_url_sha256:digest.expect("validated above").to_owned() }],
                });
            }
            if matches!(proposal.action, Action::InspectApplication { .. })
                && receipt.transient_data["observed_process_id"].as_u64()
                    != Some(u64::from(process_id))
            {
                return Err(CoreError::VerificationFailed(
                    "The application restarted after the interface snapshot".into(),
                ));
            }
            return Ok(Observation {
                observed_at: Utc::now(),
                provenance: Provenance::external(
                    ProvenanceSource::OperatingSystem,
                    "signed_application",
                ),
                summary: "Observed the approved signed bundle and running process".into(),
                evidence: vec![Evidence::SignedApplication {
                    target: observed,
                    process_id,
                }],
            });
        }
        if let Action::SetApplicationToggle {
            selector, value, ..
        } = &proposal.action
        {
            let anchor =
                crate::application_target::ApplicationToggleAnchor::from_proposal(proposal)?;
            let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
            let session = proposal
                .metadata
                .get("application_toggle_session")
                .ok_or_else(|| {
                    CoreError::VerificationFailed("Native toggle session is missing".into())
                })?;
            if proposal.expected_outcome
                != (ExpectedOutcome::ApplicationToggleValue {
                    target: target.clone(),
                    process_id: anchor.process_id,
                    binding_id: anchor.binding_id.clone(),
                    control_id: anchor.control_id.clone(),
                    selector: selector.clone(),
                    value: *value,
                })
            {
                return Err(CoreError::VerificationFailed(
                    "Native toggle verification target changed".into(),
                ));
            }
            let observed = self.0.request_in_session("native", session, "observe_application_toggle", json!({
                "application_target":target, "toggle_anchor":anchor, "action":proposal.action,
            })).await?;
            let observed_target: crate::application_target::ApplicationTarget =
                serde_json::from_value(observed["application_target"].clone())?;
            let observed_selector: crate::domain::ElementSelector =
                serde_json::from_value(observed["selector"].clone())?;
            if observed_target != target
                || observed["observed_process_id"].as_u64() != Some(u64::from(anchor.process_id))
                || observed["binding_id"].as_str() != Some(anchor.binding_id.as_str())
                || observed["control_id"].as_str() != Some(anchor.control_id.as_str())
                || observed_selector != *selector
            {
                return Err(CoreError::VerificationFailed(
                    "Native toggle process or control binding changed".into(),
                ));
            }
            let value = required_bool(&observed, "value")?;
            let observed_at = observed["observed_at"]
                .as_str()
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.to_utc())
                .ok_or_else(|| {
                    CoreError::VerificationFailed(
                        "Native toggle observation time is missing".into(),
                    )
                })?;
            return Ok(Observation {
                observed_at,
                provenance: Provenance::external(ProvenanceSource::OperatingSystem, "application_accessibility_toggle"),
                summary: "Read the exact prepared native Boolean control; external commitments remain unverified".into(),
                evidence: vec![Evidence::ApplicationToggleValue {
                    target: observed_target, process_id: anchor.process_id,
                    binding_id: anchor.binding_id, control_id: anchor.control_id, selector: observed_selector, value,
                }],
            });
        }
        if let ExpectedOutcome::ApplicationControlValue {
            target,
            control_id,
            value: _,
        } = &proposal.expected_outcome
        {
            let expected_target =
                crate::application_target::ApplicationTarget::from_proposal(proposal)?;
            if target != &expected_target {
                return Err(CoreError::VerificationFailed(
                    "Prepared control verification target changed".into(),
                ));
            }
            let observed = self
                .0
                .request(
                    "native",
                    "observe_application_control",
                    json!({
                        "application_target": target,
                        "control_id": control_id,
                    }),
                )
                .await?;
            let observed_target: crate::application_target::ApplicationTarget =
                serde_json::from_value(observed["application_target"].clone())?;
            let process_id = observed["observed_process_id"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or_else(|| {
                    CoreError::VerificationFailed(
                        "Control observation omitted its live process identity".into(),
                    )
                })?;
            let observed_control = observed["control_id"]
                .as_str()
                .ok_or_else(|| CoreError::VerificationFailed("Control ID is missing".into()))?;
            let role = observed["role"]
                .as_str()
                .ok_or_else(|| CoreError::VerificationFailed("Control role is missing".into()))?;
            let anchor: Value = serde_json::from_str(
                proposal
                    .metadata
                    .get("application_control_anchor")
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Prepared semantic control anchor is missing".into(),
                        )
                    })?,
            )?;
            if observed_target != *target
                || observed_control != control_id
                || !matches!(role, "slider" | "checkbox" | "switch")
                || observed["label"] != anchor["label"]
                || observed["ancestors"] != anchor["ancestors"]
                || anchor["role"] != role
            {
                return Err(CoreError::VerificationFailed(
                    "The signed application or learned control changed before verification".into(),
                ));
            }
            let value: crate::domain::ApplicationControlValue =
                serde_json::from_value(observed["value"].clone())?;
            value.validate().map_err(CoreError::VerificationFailed)?;
            let observed_at = observed["observed_at"]
                .as_str()
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.to_utc())
                .ok_or_else(|| {
                    CoreError::VerificationFailed(
                        "Control observation omitted its readback time".into(),
                    )
                })?;
            return Ok(Observation {
                observed_at,
                provenance: Provenance::external(
                    ProvenanceSource::OperatingSystem,
                    "application_accessibility_control",
                ),
                summary: "Observed the exact learned control on the signed foreground application"
                    .into(),
                evidence: vec![Evidence::ApplicationControlValue {
                    target: observed_target,
                    process_id,
                    control_id: observed_control.to_owned(),
                    value,
                }],
            });
        }
        if let ExpectedOutcome::ApplicationElementVisibility {
            target,
            process_id,
            binding_id,
            selector,
            visible: expected_visible,
        } = &proposal.expected_outcome
        {
            let anchor =
                crate::application_target::ApplicationActivationAnchor::from_proposal(proposal)?;
            let session = proposal
                .metadata
                .get("application_activation_session")
                .ok_or_else(|| {
                    CoreError::VerificationFailed("Native activation session is missing".into())
                })?;
            let Action::ActivateApplicationControl {
                expected_selector,
                expected_visible: action_visible,
                ..
            } = &proposal.action
            else {
                return Err(CoreError::VerificationFailed(
                    "Native activation outcome belongs to another action".into(),
                ));
            };
            if target != &crate::application_target::ApplicationTarget::from_proposal(proposal)?
                || *process_id != anchor.process_id
                || binding_id != &anchor.binding_id
                || selector != expected_selector
                || expected_visible != action_visible
            {
                return Err(CoreError::VerificationFailed(
                    "Native activation verification target changed".into(),
                ));
            }
            let observed = self.0.request_in_session("native", session, "observe_application_activation", json!({
                "application_target":target, "activation_anchor":anchor, "action":proposal.action,
            })).await?;
            let observed_target: crate::application_target::ApplicationTarget =
                serde_json::from_value(observed["application_target"].clone())?;
            let observed_selector: crate::domain::ElementSelector =
                serde_json::from_value(observed["selector"].clone())?;
            let visible = observed["visible"].as_bool().ok_or_else(|| {
                CoreError::VerificationFailed("Native visibility readback is missing".into())
            })?;
            let observed_at = observed["observed_at"]
                .as_str()
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.to_utc())
                .ok_or_else(|| {
                    CoreError::VerificationFailed(
                        "Native visibility observation time is missing".into(),
                    )
                })?;
            if observed_target != *target
                || observed["observed_process_id"].as_u64() != Some(u64::from(*process_id))
                || observed["binding_id"].as_str() != Some(binding_id.as_str())
                || observed_selector != *selector
            {
                return Err(CoreError::VerificationFailed(
                    "Native application or visibility binding changed".into(),
                ));
            }
            return Ok(Observation {
                observed_at,
                provenance: Provenance::external(ProvenanceSource::OperatingSystem, "application_accessibility_activation"),
                summary: "Read fresh UI visibility in the same signed application process; external commitments remain unverified".into(),
                evidence: vec![Evidence::ApplicationElementVisibility {
                    target: observed_target, process_id:*process_id, binding_id:binding_id.clone(), selector:observed_selector, visible,
                }],
            });
        }
        if let ExpectedOutcome::ApplicationTextValue {
            target,
            process_id,
            control_id,
            value_sha256,
            selection_location,
            selection_length,
        } = &proposal.expected_outcome
        {
            let expected_target =
                crate::application_target::ApplicationTarget::from_proposal(proposal)?;
            let anchor: crate::application_target::ApplicationTextEntryAnchor =
                serde_json::from_str(
                    proposal
                        .metadata
                        .get("application_text_entry_anchor")
                        .ok_or_else(|| {
                            CoreError::VerificationFailed(
                                "Prepared focused text-field binding is missing".into(),
                            )
                        })?,
                )?;
            anchor.validate()?;
            if target != &expected_target
                || anchor.process_id != *process_id
                || anchor.control_id != *control_id
                || anchor.expected_value_sha256 != *value_sha256
                || anchor.expected_selection_location != *selection_location
                || *selection_length != 0
            {
                return Err(CoreError::VerificationFailed(
                    "Prepared text-entry verification target changed".into(),
                ));
            }
            let session = proposal
                .metadata
                .get("application_text_entry_session")
                .ok_or_else(|| {
                    CoreError::VerificationFailed("Native text-entry session is missing".into())
                })?;
            let observed = self
                .0
                .request_in_session(
                    "native",
                    session,
                    "observe_application_text_entry",
                    json!({
                        "application_target": target,
                        "control_id": control_id,
                        "binding_id": anchor.binding_id,
                    }),
                )
                .await?;
            let observed_target: crate::application_target::ApplicationTarget =
                serde_json::from_value(observed["application_target"].clone())?;
            let observed_process_id = observed["observed_process_id"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or_else(|| {
                    CoreError::VerificationFailed(
                        "Text-field observation omitted its live process identity".into(),
                    )
                })?;
            let observed_control = observed["control_id"].as_str().ok_or_else(|| {
                CoreError::VerificationFailed("Text-field identity is missing".into())
            })?;
            let role = observed["role"].as_str().ok_or_else(|| {
                CoreError::VerificationFailed("Text-field role is missing".into())
            })?;
            let digest = observed["value_sha256"].as_str().ok_or_else(|| {
                CoreError::VerificationFailed("Text-field value digest is missing".into())
            })?;
            let cursor = observed["selection_location"].as_u64().ok_or_else(|| {
                CoreError::VerificationFailed("Text-field cursor position is missing".into())
            })?;
            let observed_selection_length =
                observed["selection_length"].as_u64().ok_or_else(|| {
                    CoreError::VerificationFailed("Text-field selection length is missing".into())
                })?;
            let observed_at = observed["observed_at"]
                .as_str()
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.to_utc())
                .ok_or_else(|| {
                    CoreError::VerificationFailed(
                        "Text-field observation omitted its readback time".into(),
                    )
                })?;
            if observed_target != *target
                || observed_process_id != *process_id
                || observed_control != control_id
                || role != anchor.role
                || observed["label"] != anchor.label
                || !crate::features::valid_lower_hex_digest(digest)
                || cursor > 1_052_672
                || observed_selection_length > 1_048_576
            {
                return Err(CoreError::VerificationFailed(
                    "The signed app or focused field changed before text verification".into(),
                ));
            }
            return Ok(Observation {
                observed_at,
                provenance: Provenance::external(
                    ProvenanceSource::OperatingSystem,
                    "application_accessibility_text_field",
                ),
                summary: "Read a fresh value digest from the same signed foreground text field"
                    .into(),
                evidence: vec![Evidence::ApplicationTextValue {
                    target: observed_target,
                    process_id: observed_process_id,
                    control_id: observed_control.to_owned(),
                    value_sha256: digest.to_owned(),
                    selection_location: cursor,
                    selection_length: observed_selection_length,
                }],
            });
        }
        if let ExpectedOutcome::BrowserScrolled { target, .. } = &proposal.expected_outcome {
            let value = self
                .0
                .request(
                    "browser",
                    "scroll_readback",
                    json!({"browser_target":target}),
                )
                .await?;
            let observed_target: crate::browser_target::BrowserTarget =
                serde_json::from_value(value["browser_target"].clone())?;
            observed_target.validate()?;
            let scroll_x = value["scroll_x"].as_f64().ok_or_else(|| {
                CoreError::VerificationFailed(
                    "Browser omitted its horizontal scroll position".into(),
                )
            })?;
            let scroll_y = value["scroll_y"].as_f64().ok_or_else(|| {
                CoreError::VerificationFailed("Browser omitted its vertical scroll position".into())
            })?;
            if observed_target != *target
                || !scroll_x.is_finite()
                || !scroll_y.is_finite()
                || !(-10_000_000.0..=10_000_000.0).contains(&scroll_x)
                || !(0.0..=10_000_000.0).contains(&scroll_y)
            {
                return Err(CoreError::VerificationFailed(
                    "The paired browser document or scroll position changed before readback".into(),
                ));
            }
            return Ok(Observation {
                observed_at: Utc::now(),
                provenance: Provenance::external(
                    ProvenanceSource::Browser,
                    "paired_browser_scroll_position",
                ),
                summary: "Read the scroll position from the same active paired browser document"
                    .into(),
                evidence: vec![Evidence::BrowserScrollPosition {
                    target: observed_target,
                    scroll_x,
                    scroll_y,
                }],
            });
        }
        if let ExpectedOutcome::BrowserTextFound {
            target,
            query_sha256,
        } = &proposal.expected_outcome
        {
            let Action::FindBrowserText { query } = &proposal.action else {
                return Err(CoreError::VerificationFailed(
                    "Browser text-search verifier received another action".into(),
                ));
            };
            let value = self
                .0
                .request(
                    "browser",
                    "find_text_readback",
                    json!({"browser_target":target,"query":query}),
                )
                .await?;
            let observed_target: crate::browser_target::BrowserTarget =
                serde_json::from_value(value["browser_target"].clone())?;
            observed_target.validate()?;
            let searched = value["searched"].as_bool().unwrap_or(false);
            let found = value["found"].as_bool().ok_or_else(|| {
                CoreError::VerificationFailed("Browser omitted the text-search result".into())
            })?;
            let dispatched_result = receipt.transient_data["found"].as_bool().ok_or_else(|| {
                CoreError::VerificationFailed(
                    "Browser omitted the dispatched text-search result".into(),
                )
            })?;
            if observed_target != *target || !searched || found != dispatched_result {
                return Err(CoreError::VerificationFailed(
                    "Paired page or text-search selection changed before readback".into(),
                ));
            }
            return Ok(Observation {
                observed_at: Utc::now(),
                provenance: Provenance::external(
                    ProvenanceSource::Browser,
                    "paired_browser_visible_text_search",
                ),
                summary: if found {
                    "Selected and verified a visible text match on the paired page".into()
                } else {
                    "Searched the paired page and verified that no visible match was selected"
                        .into()
                },
                evidence: vec![Evidence::BrowserTextFound {
                    target: observed_target,
                    query_sha256: query_sha256.clone(),
                    searched,
                    found,
                }],
            });
        }
        if let ExpectedOutcome::BrowserTabControlled {
            target,
            operation,
            after,
            ..
        } = &proposal.expected_outcome
        {
            if operation.is_tab_metadata_change() {
                let mut payload = json!({
                    "browser_target": target,
                    "operation": operation,
                    "expected_state": after,
                });
                if operation.is_navigation() {
                    let minimum_navigation_generation = match after {
                        crate::domain::BrowserTabState::Navigation {
                            navigation_generation,
                        } => *navigation_generation,
                        _ => {
                            return Err(CoreError::VerificationFailed(
                                "Browser navigation has no expected generation".into(),
                            ));
                        }
                    };
                    payload["minimum_navigation_generation"] = json!(minimum_navigation_generation);
                }
                if *operation == crate::domain::BrowserTabOperation::ReopenLastClosedTab {
                    let expected_session_id = match after {
                        crate::domain::BrowserTabState::RestoredTabSession {
                            session_id, ..
                        } => session_id,
                        _ => {
                            return Err(CoreError::VerificationFailed(
                                "Reopened tab has no prepared session identity".into(),
                            ));
                        }
                    };
                    let restored_session_id = receipt.transient_data["session_id"]
                        .as_str()
                        .filter(|value| *value == expected_session_id)
                        .ok_or_else(|| {
                            CoreError::VerificationFailed(
                                "Browser restored a different closed-tab session".into(),
                            )
                        })?;
                    let restored_tab_id = receipt.transient_data["tab_id"]
                        .as_i64()
                        .and_then(|value| i32::try_from(value).ok())
                        .filter(|value| *value >= 0)
                        .ok_or_else(|| {
                            CoreError::VerificationFailed(
                                "Browser omitted the restored tab identity".into(),
                            )
                        })?;
                    let restored_window_id = receipt.transient_data["window_id"]
                        .as_i64()
                        .and_then(|value| i32::try_from(value).ok())
                        .filter(|value| *value >= 0)
                        .ok_or_else(|| {
                            CoreError::VerificationFailed(
                                "Browser omitted the restored window identity".into(),
                            )
                        })?;
                    payload["restored_session_id"] = json!(restored_session_id);
                    payload["restored_tab_id"] = json!(restored_tab_id);
                    payload["restored_window_id"] = json!(restored_window_id);
                }
                let value = self
                    .0
                    .request("browser", "tab_control_metadata_readback", payload.clone())
                    .await?;
                let tab_id = value["tab_id"]
                    .as_i64()
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Browser omitted the navigated tab identity".into(),
                        )
                    })?;
                let window_id = value["window_id"]
                    .as_i64()
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Browser omitted the navigated window identity".into(),
                        )
                    })?;
                let state: crate::domain::BrowserTabState =
                    serde_json::from_value(value["state"].clone()).map_err(|_| {
                        CoreError::VerificationFailed(
                            "Browser omitted its navigation generation".into(),
                        )
                    })?;
                let (expected_tab_id, expected_window_id) = match (operation, after) {
                    (
                        crate::domain::BrowserTabOperation::Reload
                        | crate::domain::BrowserTabOperation::GoBack
                        | crate::domain::BrowserTabOperation::GoForward
                        | crate::domain::BrowserTabOperation::CloseTab,
                        _,
                    ) => (target.tab_id, target.window_id),
                    (
                        crate::domain::BrowserTabOperation::PreviousTab
                        | crate::domain::BrowserTabOperation::NextTab,
                        crate::domain::BrowserTabState::ActiveTab { tab_id, window_id },
                    ) => (*tab_id, *window_id),
                    (
                        crate::domain::BrowserTabOperation::ReopenLastClosedTab,
                        crate::domain::BrowserTabState::RestoredTabSession { .. },
                    ) => (
                        payload["restored_tab_id"].as_i64().unwrap_or(-1) as i32,
                        payload["restored_window_id"].as_i64().unwrap_or(-1) as i32,
                    ),
                    _ => {
                        return Err(CoreError::VerificationFailed(
                            "Browser tab metadata does not match the prepared operation".into(),
                        ));
                    }
                };
                if tab_id != expected_tab_id || window_id != expected_window_id {
                    return Err(CoreError::VerificationFailed(
                        "Browser navigation readback belongs to another tab".into(),
                    ));
                }
                return Ok(Observation {
                    observed_at: Utc::now(),
                    provenance: Provenance::external(
                        ProvenanceSource::Browser,
                        "paired_browser_tab_navigation_metadata",
                    ),
                    summary: "Verified a navigation generation for the requested Chrome tab using tab metadata only".into(),
                    evidence: vec![Evidence::BrowserTabMetadata {
                        tab_id,
                        window_id,
                        operation: *operation,
                        state,
                    }],
                });
            }
            let value = self
                .0
                .request(
                    "browser",
                    "tab_control_readback",
                    json!({"browser_target":target,"operation":operation}),
                )
                .await?;
            let observed_target: crate::browser_target::BrowserTarget =
                serde_json::from_value(value["browser_target"].clone())?;
            observed_target.validate()?;
            let state: crate::domain::BrowserTabState =
                serde_json::from_value(value["state"].clone()).map_err(|_| {
                    CoreError::VerificationFailed(
                        "Browser omitted its tab-control state readback".into(),
                    )
                })?;
            if observed_target != *target {
                return Err(CoreError::VerificationFailed(
                    "The paired browser tab changed before tab-control readback".into(),
                ));
            }
            return Ok(Observation {
                observed_at: Utc::now(),
                provenance: Provenance::external(
                    ProvenanceSource::Browser,
                    "paired_browser_tab_control_state",
                ),
                summary: "Read the tab-control state from the same active paired browser tab"
                    .into(),
                evidence: vec![Evidence::BrowserTabState {
                    target: observed_target,
                    state,
                }],
            });
        }
        let expected_navigation_url = match &proposal.action {
            Action::NavigateUrl { url, .. } => Some(url.as_str()),
            Action::FollowBrowserLink { .. } => Some(
                proposal
                    .metadata
                    .get("browser_link_url")
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Prepared browser link destination is unavailable".into(),
                        )
                    })?
                    .as_str(),
            ),
            _ => None,
        };
        if let Some(url) = expected_navigation_url {
            let target: crate::browser_target::BrowserTarget = serde_json::from_value(
                receipt
                    .transient_data
                    .get("browser_target")
                    .cloned()
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Browser navigation omitted its resulting target".into(),
                        )
                    })?,
            )?;
            target.validate()?;
            let observed: crate::browser_target::BrowserTarget =
                serde_json::from_value(self.0.request("browser", "binding", json!({})).await?)?;
            observed.validate()?;
            if target != observed || observed.url != *url {
                return Err(CoreError::VerificationFailed(
                    "Browser navigation target changed before verification".into(),
                ));
            }
            return Ok(Observation {
                observed_at: Utc::now(),
                provenance: Provenance::external(
                    ProvenanceSource::OperatingSystem,
                    "paired_browser",
                ),
                summary: "Observed the approved URL in the resulting paired document".into(),
                evidence: vec![Evidence::BrowserState { url: observed.url }],
            });
        }
        if let ExpectedOutcome::Condition { condition } = &proposal.expected_outcome
            && !matches!(
                condition,
                Condition::FileExists { .. }
                    | Condition::FileAbsent { .. }
                    | Condition::FolderExists { .. }
            )
        {
            let app = match &proposal.action {
                Action::ClickElement { application, .. }
                | Action::TypeText { application, .. }
                | Action::PressShortcut { application, .. } => Some(application.as_str()),
                _ => None,
            };
            let evidence = self.0.observe_condition(condition, app).await?;
            let provenance_source = match condition {
                Condition::UrlEquals { .. }
                | Condition::BrowserControlValue { .. }
                | Condition::BrowserFieldValue { .. }
                | Condition::BrowserElementVisibility { .. }
                | Condition::BrowserSelectValue { .. } => ProvenanceSource::Browser,
                Condition::ElementPresent { selector } if selector.browser_selector.is_some() => {
                    ProvenanceSource::Browser
                }
                _ => ProvenanceSource::OperatingSystem,
            };
            return Ok(Observation {
                observed_at: Utc::now(),
                provenance: Provenance {
                    source: provenance_source,
                    trust: TrustClass::Observation,
                    source_id: Some(proposal.id.to_string()),
                    parent_ids: Vec::new(),
                },
                summary: crate::redaction::redact_for_persistence(&serde_json::to_string(
                    &evidence,
                )?),
                evidence: vec![evidence],
            });
        }
        DeterministicObserver.observe(proposal, receipt).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn screen_guidance_query_reaches_the_foreground_browser() {
        let bridge = Arc::new(AdapterBridge::new(
            crate::storage::LocalStore::deferred(std::path::Path::new(":memory:")).unwrap(),
        ));
        let (native_tx, mut native_rx) = mpsc::channel(1);
        let (browser_tx, mut browser_rx) = mpsc::channel(1);
        for (domain, session, client, requests) in [
            (
                "native",
                "native-session",
                wire::ClientKind::Macos,
                native_tx,
            ),
            (
                "browser",
                "browser-session",
                wire::ClientKind::Browser,
                browser_tx,
            ),
        ] {
            bridge
                .register(
                    domain,
                    session,
                    client as i32,
                    AdapterEndpoint {
                        requests,
                        cancellations: None,
                        terminate: tokio::sync::watch::channel(false).0,
                    },
                    &[],
                )
                .await
                .unwrap();
        }
        for native_shown in [false, true] {
            let caller = bridge.clone();
            let reference =
                tokio::spawn(async move { caller.reference(false, "screen", Some("save")).await });
            let native = native_rx.recv().await.unwrap();
            let native_payload: Value = serde_json::from_str(&native.json).unwrap();
            assert_eq!(native_payload["highlight_query"], "save");
            bridge
                .complete(
                    "native-session",
                    wire::AdapterResult {
                        request_id: native.request_id,
                        success: true,
                        json: json!({
                            "available":true,
                            "active_application":"com.google.Chrome",
                            "visual_guidance":{
                                "status":if native_shown { "shown" } else { "unavailable" },
                                "target_label":"Save"
                            }
                        })
                        .to_string(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let browser = browser_rx.recv().await.unwrap();
            assert_eq!(browser.operation, "reference");
            let browser_payload: Value = serde_json::from_str(&browser.json).unwrap();
            if native_shown {
                assert!(browser_payload.get("highlight_query").is_none());
                assert_eq!(browser_payload["clear_highlight"], true);
            } else {
                assert_eq!(browser_payload, native_payload);
            }
            let mut browser_state = json!({"available":true,"url":"https://example.com/editor"});
            if !native_shown {
                browser_state["visual_guidance"] = json!({"status":"shown","target_label":"Save"});
            }
            bridge
                .complete(
                    "browser-session",
                    wire::AdapterResult {
                        request_id: browser.request_id,
                        success: true,
                        json: browser_state.to_string(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let selected = crate::context::select_live_reference(reference.await.unwrap());
            assert_eq!(selected.source, "current_reference_browser");
            assert_eq!(selected.state["visual_guidance"]["status"], "shown");
            assert_eq!(selected.state["visual_guidance"]["target_label"], "Save");
        }
    }

    #[tokio::test]
    async fn excluded_native_reference_skips_the_paired_browser_read() {
        let bridge = Arc::new(AdapterBridge::new(
            crate::storage::LocalStore::deferred(std::path::Path::new(":memory:")).unwrap(),
        ));
        let (native_tx, mut native_rx) = mpsc::channel(1);
        bridge
            .register(
                "native",
                "native-session",
                wire::ClientKind::Macos as i32,
                AdapterEndpoint {
                    requests: native_tx,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[],
            )
            .await
            .unwrap();
        let (browser_tx, mut browser_rx) = mpsc::channel(1);
        bridge
            .register(
                "browser",
                "browser-session",
                wire::ClientKind::Browser as i32,
                AdapterEndpoint {
                    requests: browser_tx,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[],
            )
            .await
            .unwrap();

        let caller = bridge.clone();
        let reference = tokio::spawn(async move { caller.reference(true, "screen", None).await });
        let request = native_rx.recv().await.unwrap();
        assert_eq!(request.operation, "reference");
        bridge
            .complete(
                "native-session",
                wire::AdapterResult {
                    request_id: request.request_id,
                    success: true,
                    json: serde_json::json!({
                        "available": false,
                        "active_application": "com.example.vault",
                        "application_name": "Vault",
                        "screen_observation_excluded": true
                    })
                    .to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let observations = reference.await.unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].source, "native");
        assert_eq!(observations[0].state["screen_observation_excluded"], true);
        assert!(browser_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn full_dispatch_queue_does_not_create_unsettleable_cancellation_records() {
        let bridge = Arc::new(AdapterBridge::new(
            crate::storage::LocalStore::deferred(std::path::Path::new(":memory:")).unwrap(),
        ));
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(wire::AdapterRequest::default()).unwrap();
        let (control, mut cancellations) = mpsc::channel(1);
        bridge
            .register(
                "native",
                "session",
                wire::ClientKind::Macos as i32,
                AdapterEndpoint {
                    requests: tx,
                    cancellations: Some(control),
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[],
            )
            .await
            .unwrap();
        assert!(matches!(
            bridge.request("native", "reference", json!({})).await,
            Err(CoreError::Busy(_))
        ));
        let requests = bridge.requests.lock().unwrap();
        assert!(requests.pending.is_empty());
        assert!(requests.retired.is_empty());
        assert!(cancellations.try_recv().is_err());
    }

    #[tokio::test]
    async fn native_peers_without_negotiated_control_support_never_receive_control_actions() {
        let bridge = AdapterBridge::new(
            crate::storage::LocalStore::deferred(std::path::Path::new(":memory:")).unwrap(),
        );
        let (tx, mut rx) = mpsc::channel(1);
        bridge
            .register(
                "native",
                "older-mac-session",
                wire::ClientKind::Macos as i32,
                AdapterEndpoint {
                    requests: tx,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[],
            )
            .await
            .unwrap();
        assert!(
            !bridge
                .supports_feature("native", "application_control_v1")
                .await
        );
        for action in [
            "set_application_control",
            "type_text",
            "activate_application_control",
            "set_application_toggle",
            "inspect_application",
        ] {
            assert!(
                bridge
                    .request("native", "execute", json!({"action":{"type":action}}))
                    .await
                    .is_err()
            );
        }
        for operation in [
            "prepare_application_toggle",
            "refresh_application_toggle",
            "observe_application_toggle",
        ] {
            assert!(
                bridge
                    .request("native", operation, json!({}))
                    .await
                    .is_err()
            );
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn cancellation_ack_and_late_reply_preserve_the_session_and_reject_other_peers() {
        let bridge = Arc::new(AdapterBridge::new(
            crate::storage::LocalStore::deferred(std::path::Path::new(":memory:")).unwrap(),
        ));
        let (tx, mut rx) = mpsc::channel(2);
        let (control, mut cancellations) = mpsc::channel(2);
        let (terminate, _terminated) = tokio::sync::watch::channel(false);
        bridge
            .register(
                "native",
                "session",
                wire::ClientKind::Macos as i32,
                AdapterEndpoint {
                    requests: tx,
                    cancellations: Some(control),
                    terminate,
                },
                &[],
            )
            .await
            .unwrap();
        let caller = bridge.clone();
        let task =
            tokio::spawn(async move { caller.request("native", "reference", json!({})).await });
        let request = rx.recv().await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let cancellation = cancellations.recv().await.unwrap();
        assert_eq!(cancellation.request_id, request.request_id);
        let response = wire::AdapterResult {
            request_id: request.request_id.clone(),
            success: true,
            json: "{}".into(),
            ..Default::default()
        };
        assert!(
            bridge
                .complete("another-session", response.clone())
                .await
                .is_err()
        );
        assert!(
            bridge
                .acknowledge_cancel("another-session", &request.request_id)
                .is_err()
        );
        bridge
            .acknowledge_cancel("session", &request.request_id)
            .unwrap();
        assert!(
            bridge
                .complete("session", response.clone())
                .await
                .unwrap()
                .is_some()
        );
        assert!(bridge.complete("session", response).await.is_err());
        assert!(bridge.requests.lock().unwrap().retired.is_empty());

        let caller = bridge.clone();
        let next =
            tokio::spawn(async move { caller.request("native", "reference", json!({})).await });
        let request = rx.recv().await.unwrap();
        bridge
            .complete(
                "session",
                wire::AdapterResult {
                    request_id: request.request_id,
                    success: true,
                    json: "{\"live\":true}".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(next.await.unwrap().unwrap()["live"], true);
    }

    #[tokio::test]
    async fn a_cancelled_queued_request_is_suppressed_before_ipc_dispatch() {
        let bridge = Arc::new(AdapterBridge::new(
            crate::storage::LocalStore::deferred(std::path::Path::new(":memory:")).unwrap(),
        ));
        let (tx, mut rx) = mpsc::channel(1);
        bridge
            .register(
                "native",
                "session",
                wire::ClientKind::Macos as i32,
                AdapterEndpoint {
                    requests: tx,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[],
            )
            .await
            .unwrap();
        let caller = bridge.clone();
        let task =
            tokio::spawn(async move { caller.request("native", "reference", json!({})).await });
        let queued = rx.recv().await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!bridge.is_pending("session", &queued.request_id));
        let suppressed = bridge
            .cancelled_before_send("session", &queued.request_id)
            .unwrap()
            .unwrap();
        assert!(suppressed.never_sent);
        assert!(bridge.requests.lock().unwrap().retired.is_empty());
    }
    #[tokio::test]
    async fn cancelled_requests_accept_correlated_late_replies_without_reviving_waiters() {
        let bridge = Arc::new(AdapterBridge::new(
            crate::storage::LocalStore::deferred(std::path::Path::new(":memory:")).unwrap(),
        ));
        let (tx, mut rx) = mpsc::channel(1);
        bridge
            .register(
                "native",
                "session",
                wire::ClientKind::Macos as i32,
                AdapterEndpoint {
                    requests: tx,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[],
            )
            .await
            .unwrap();
        let pending_bridge = bridge.clone();
        let task = tokio::spawn(async move {
            pending_bridge
                .request(
                    "native",
                    "application_identity",
                    json!({"application":"com.example.App"}),
                )
                .await
        });
        let request = rx.recv().await.unwrap();
        assert_eq!(bridge.requests.lock().unwrap().pending.len(), 1);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(bridge.requests.lock().unwrap().pending.is_empty());
        assert!(
            bridge
                .complete(
                    "session",
                    wire::AdapterResult {
                        request_id: request.request_id,
                        success: true,
                        json: "{}".into(),
                        ..Default::default()
                    }
                )
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn application_identity_cannot_be_supplied_in_unchecked_json() {
        let bridge = Arc::new(AdapterBridge::new(
            crate::storage::LocalStore::deferred(std::path::Path::new(":memory:")).unwrap(),
        ));
        let (tx, mut rx) = mpsc::channel(1);
        bridge
            .register(
                "native",
                "session",
                wire::ClientKind::Macos as i32,
                AdapterEndpoint {
                    requests: tx,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[],
            )
            .await
            .unwrap();
        let pending_bridge = bridge.clone();
        let task = tokio::spawn(async move {
            pending_bridge
                .request(
                    "native",
                    "application_identity",
                    json!({"application":"com.example.App"}),
                )
                .await
        });
        let request = rx.recv().await.unwrap();
        bridge.complete("session", wire::AdapterResult { request_id:request.request_id, success:true,
            json:json!({"application_target":{"identifier":"com.example.App"},"observed_process_id":1}).to_string(), ..Default::default() }).await.unwrap();
        assert!(
            task.await
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("typed signed identity")
        );
    }

    #[tokio::test]
    #[ignore = "release-mode adapter bridge latency measurement"]
    async fn explicit_reference_bridge_latency() {
        use std::time::Instant;

        const SAMPLES: usize = 1000;
        let store = crate::storage::LocalStore::deferred(std::path::Path::new(":memory:")).unwrap();
        let bridge = Arc::new(AdapterBridge::new(store));
        let (native_tx, mut native_rx) = mpsc::channel(8);
        let (browser_tx, mut browser_rx) = mpsc::channel(8);
        bridge
            .register(
                "native",
                "reference-benchmark-native",
                wire::ClientKind::Macos as i32,
                AdapterEndpoint {
                    requests: native_tx,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[],
            )
            .await
            .unwrap();
        bridge
            .register(
                "browser",
                "reference-benchmark-browser",
                wire::ClientKind::Browser as i32,
                AdapterEndpoint {
                    requests: browser_tx,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[],
            )
            .await
            .unwrap();
        let native_bridge = bridge.clone();
        let native = tokio::spawn(async move {
            while let Some(request) = native_rx.recv().await {
                native_bridge
                    .complete(
                        "reference-benchmark-native",
                        wire::AdapterResult {
                            request_id: request.request_id,
                            success: true,
                            json: json!({"available":true,"active_application":"com.apple.finder","application_name":"Finder","active_window":"Downloads","selected_text":"fixture"}).to_string(),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
        });
        let browser_bridge = bridge.clone();
        let browser = tokio::spawn(async move {
            while let Some(request) = browser_rx.recv().await {
                browser_bridge
                    .complete(
                        "reference-benchmark-browser",
                        wire::AdapterResult {
                            request_id: request.request_id,
                            success: true,
                            json: json!({"available":false}).to_string(),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
        });

        let mut samples = Vec::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            let started = Instant::now();
            let observations = bridge.reference(false, "window", None).await;
            let selected = crate::context::select_live_reference(observations);
            assert_eq!(selected.source, "current_reference_native");
            samples.push(started.elapsed().as_nanos());
        }
        samples.sort_unstable();
        let percentile = |percent: usize| {
            let index = (samples.len() * percent).div_ceil(100).saturating_sub(1);
            samples[index]
        };
        eprintln!(
            "explicit reference bridge samples={SAMPLES} p50_ns={} p95_ns={} p99_ns={}",
            percentile(50),
            percentile(95),
            percentile(99)
        );
        native.abort();
        browser.abort();
    }
}
