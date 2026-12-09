use std::sync::Arc;

use chrono::Utc;
use sage_protocol::PROTOCOL_VERSION;
use sage_protocol::sage::ipc::v2 as wire;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{Duration, timeout};
use uuid::Uuid;
use zeroize::Zeroize;

use crate::config::IpcEndpoint;
use crate::domain::{Task, TaskStatus};
use crate::engine::{ApprovalResolution, SageCore};
use crate::error::{CoreError, CoreResult};
use crate::events::{CoreEvent, CoreEventKind};
use crate::ipc::auth::{FeatureAuthentication, IpcAuthenticator};
use crate::ipc::codec::{read_frame, write_frame};
use crate::ipc::dispatch::PeerIpcSession;
use crate::policy::RiskLevel;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WORLD_MODEL_FEATURE: &str = "world_model_v1";
const APPLICATION_CONTROL_FEATURE: &str = "application_control_v1";
const APPLICATION_TEXT_ENTRY_FEATURE: &str = "application_text_entry_v1";
const APPLICATION_EDITING_FEATURE: &str = "application_editing_v1";
const APPLICATION_WINDOW_FEATURE: &str = "application_window_control_v1";
const APPLICATION_CLOSE_FEATURE: &str = "application_close_v1";
const APPLICATION_ACTIVATION_FEATURE: &str = "application_activation_v1";
const APPLICATION_TOGGLE_FEATURE: &str = "application_toggle_v1";
const PROCEDURE_EXECUTION_FEATURE: &str = "procedure_execution_v1";
const NATIVE_FILE_STREAM_FEATURE: &str = "native_file_stream_v1";
const LAN_DEVICE_DISCOVERY_FEATURE: &str = "lan_device_discovery_v1";
const LAN_RENDERER_OBSERVATION_FEATURE: &str = "lan_renderer_observation_v1";
const SAGE_PEER_DISCOVERY_FEATURE: &str = "sage_peer_discovery_v1";
const SAGE_PEER_PAIRING_FEATURE: &str = "sage_peer_pairing_v1";
const DIRECT_COMPANION_PAIRING_FEATURE: &str = "companion_direct_pairing_v1";
const MODEL_CONFIGURATION_FEATURE: &str = "model_configuration_v1";
const DEVICE_DIRECTORY_FEATURE: &str = "device_directory_v1";
const SETUP_CHECKS_FEATURE: &str = "setup_checks_v1";
const SETUP_CANCELLATION_FEATURE: &str = "setup_checks_v2";
const BROWSER_TAB_OPENING_FEATURE: &str = crate::browser_launch::FEATURE;
const NATIVE_READINESS_FEATURE: &str = "native_readiness_v1";
const APPLICATION_INSPECTION_FEATURE: &str = "application_inspection_v1";

fn requires_setup_checks(command: &wire::UiCommand) -> bool {
    match command.command.as_ref() {
        Some(wire::ui_command::Command::SubmitTask(submit)) => {
            submit.model_connection_check
                || submit.setup_folder_check
                || submit.expected_model_revision != 0
        }
        Some(wire::ui_command::Command::WorldModelCommand(command)) => matches!(
            command.operation.as_str(),
            "check_setup_accessibility" | "check_setup_browser"
        ),
        _ => false,
    }
}

fn requires_lan_device_discovery_feature(operation: &str) -> bool {
    operation == "discover_upnp_media_renderers"
}

fn requires_lan_renderer_observation_feature(operation: &str) -> bool {
    matches!(
        operation,
        "observe_upnp_transport" | "observe_upnp_protocol_info"
    )
}

fn requires_sage_peer_discovery_feature(command: &wire::UiCommand) -> bool {
    matches!(
        command.command.as_ref(),
        Some(wire::ui_command::Command::PeerCommand(_))
    )
}

fn requires_sage_peer_pairing_feature(command: &wire::UiCommand) -> bool {
    matches!(
        command.command.as_ref(),
        Some(wire::ui_command::Command::PeerCommand(wire::PeerCommand {
            command: Some(
                wire::peer_command::Command::CreateInvitation(_)
                    | wire::peer_command::Command::JoinInvitation(_)
                    | wire::peer_command::Command::Confirmation(_)
                    | wire::peer_command::Command::Cancel(_)
            ),
        }))
    )
}

fn requires_direct_companion_pairing(command: &wire::UiCommand) -> bool {
    match command.command.as_ref() {
        Some(wire::ui_command::Command::PeerCommand(peer)) => match peer.command.as_ref() {
            Some(wire::peer_command::Command::CreateInvitation(request)) => request.direct_companion,
            Some(wire::peer_command::Command::JoinInvitation(request)) => {
                request.qr_payload.starts_with(sage_peer::DIRECT_PAIRING_PREFIX)
            }
            _ => false,
        },
        _ => false,
    }
}

fn requires_companion_reconnect(command: &wire::UiCommand) -> bool {
    matches!(
        command.command.as_ref(),
        Some(wire::ui_command::Command::PeerCommand(wire::PeerCommand {
            command: Some(wire::peer_command::Command::StartReconnectListener(_)
                | wire::peer_command::Command::StopReconnectListener(_)),
        }))
    )
}

fn negotiated_lan_renderer_observation(features: &[String]) -> bool {
    features
        .iter()
        .any(|feature| feature == LAN_RENDERER_OBSERVATION_FEATURE)
        && features
            .iter()
            .any(|feature| feature == LAN_DEVICE_DISCOVERY_FEATURE)
}

fn requires_procedure_execution_feature(operation: &str) -> bool {
    matches!(
        operation,
        "run_goal" | "run_controller" | "run_stream_procedure" | "run_file_stream_copy"
    )
}

fn requires_native_file_stream_feature(operation: &str) -> bool {
    matches!(operation, "run_stream_procedure" | "run_file_stream_copy")
}

fn unavailable_intent_detail(
    intent: &crate::intent::CompiledIntent,
    browser_tab_opening_available: bool,
) -> &'static str {
    if !browser_tab_opening_available
        && intent
            .steps
            .iter()
            .any(|step| matches!(step.action, crate::domain::Action::OpenBrowserTab { .. }))
    {
        if intent.direct_browser_launch().is_some() {
            "Chrome will open first. Its Sage companion must connect before the URL can be sent."
        } else {
            "The Sage Chrome companion is not connected with verified new-tab support. No URL will be sent."
        }
    } else {
        "A required action is unavailable on this device or its native connection is offline."
    }
}

fn negotiate_features(client_kind: i32, client_features: &[String]) -> Vec<String> {
    let mut negotiated = Vec::new();
    if client_kind == wire::ClientKind::Macos as i32 && cfg!(target_os="macos")
        && [crate::companion_sessions::FEATURE,SAGE_PEER_DISCOVERY_FEATURE,SAGE_PEER_PAIRING_FEATURE].iter().all(|required|client_features.iter().any(|feature|feature==required)) {
        negotiated.push(crate::companion_sessions::FEATURE.to_owned());
        if client_features.iter().any(|feature|feature==DIRECT_COMPANION_PAIRING_FEATURE) {
            negotiated.push(DIRECT_COMPANION_PAIRING_FEATURE.to_owned());
        }
        if client_features.iter().any(|feature| feature == crate::companion_sessions::RECONNECT_FEATURE) {
            negotiated.push(crate::companion_sessions::RECONNECT_FEATURE.to_owned());
        }
    }
    // The exact package identity participates in the authenticated feature
    // transcript, so a new UI cannot silently attach to an older daemon.
    let build_feature = runtime_build_feature();
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.iter().any(|feature|feature==DEVICE_DIRECTORY_FEATURE)
    {
        negotiated.push(DEVICE_DIRECTORY_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.contains(&build_feature)
    {
        negotiated.push(build_feature);
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::application_context::FEATURE)
    {
        negotiated.push(crate::application_context::FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::screen_formula::FEATURE)
    {
        negotiated.push(crate::screen_formula::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::screen_diagram::FEATURE)
    {
        negotiated.push(crate::screen_diagram::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::application_menu::FEATURE)
    {
        negotiated.push(crate::application_menu::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::document_image::FEATURE)
    {
        negotiated.push(crate::document_image::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::editor_line_wrap::FEATURE)
    {
        negotiated.push(crate::editor_line_wrap::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32 && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::application_capabilities::FEATURE)
    {
        negotiated.push(crate::application_capabilities::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32 && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::editor_watch::FEATURE)
    {
        negotiated.push(crate::editor_watch::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::screenshot_request::FEATURE)
    {
        negotiated.push(crate::screenshot_request::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && [
            SETUP_CANCELLATION_FEATURE,
            MODEL_CONFIGURATION_FEATURE,
            WORLD_MODEL_FEATURE,
        ]
        .iter()
        .all(|required| client_features.iter().any(|feature| feature == required))
    {
        negotiated.push(SETUP_CANCELLATION_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Browser as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == BROWSER_TAB_OPENING_FEATURE)
    {
        negotiated.push(BROWSER_TAB_OPENING_FEATURE.to_owned());
        if client_features.iter().any(|feature| feature == crate::browser_form::FEATURE) {
            negotiated.push(crate::browser_form::FEATURE.into());
        }
        if client_features.iter().any(|feature| feature == crate::workspace_capture::BROWSER_FEATURE) {
            negotiated.push(crate::workspace_capture::BROWSER_FEATURE.into());
        }
        if client_features.iter().any(|feature| feature == crate::browser_download::FEATURE) {
            negotiated.push(crate::browser_download::FEATURE.to_owned());
            if client_features.iter().any(|feature| feature == crate::browser_download::HISTORY_FEATURE) {
                negotiated.push(crate::browser_download::HISTORY_FEATURE.to_owned());
            }
            if client_features.iter().any(|feature| feature == crate::browser_download::FILTER_FEATURE) {
                negotiated.push(crate::browser_download::FILTER_FEATURE.to_owned());
            }
        }
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == NATIVE_READINESS_FEATURE)
    {
        negotiated.push(NATIVE_READINESS_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == APPLICATION_INSPECTION_FEATURE)
    {
        negotiated.push(APPLICATION_INSPECTION_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32 && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::conversation_navigation::FEATURE) {
        negotiated.push(crate::conversation_navigation::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32 && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::workspace_capture::NATIVE_FEATURE) {
        negotiated.push(crate::workspace_capture::NATIVE_FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32 && cfg!(target_os = "macos") {
        for feature in [crate::file_activity::FEATURE, crate::stored_data::FEATURE, crate::sage_preferences::NATIVE_FEATURE] {
            if client_features.iter().any(|value| value == feature) {
                negotiated.push(feature.into());
            }
        }
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::share_reference::FEATURE)
    {
        negotiated.push(crate::share_reference::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32 && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::airdrop::FEATURE)
    {
        negotiated.push(crate::airdrop::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32 && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::local_item_open::FEATURE)
    {
        negotiated.push(crate::local_item_open::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32 && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::pdf_navigation::FEATURE)
    {
        negotiated.push(crate::pdf_navigation::FEATURE.into());
        if client_features.iter().any(|feature| feature == crate::pdf_navigation::PASSAGE_FEATURE) {
            negotiated.push(crate::pdf_navigation::PASSAGE_FEATURE.into());
        }
        if client_features
            .iter()
            .any(|feature| feature == crate::pdf_navigation::SCAN_FEATURE)
        {
            negotiated.push(crate::pdf_navigation::SCAN_FEATURE.into());
        }
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == crate::finder_selection::FEATURE)
    {
        negotiated.push(crate::finder_selection::FEATURE.into());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && [
            SETUP_CHECKS_FEATURE,
            MODEL_CONFIGURATION_FEATURE,
            WORLD_MODEL_FEATURE,
        ]
        .iter()
        .all(|required| client_features.iter().any(|feature| feature == required))
    {
        negotiated.push(SETUP_CHECKS_FEATURE.to_owned());
    }

    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == APPLICATION_TOGGLE_FEATURE)
    {
        negotiated.push(APPLICATION_TOGGLE_FEATURE.to_owned());
    }

    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == MODEL_CONFIGURATION_FEATURE)
    {
        negotiated.push(MODEL_CONFIGURATION_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == APPLICATION_ACTIVATION_FEATURE)
    {
        negotiated.push(APPLICATION_ACTIVATION_FEATURE.to_owned());
    }
    if client_features
        .iter()
        .any(|feature| feature == WORLD_MODEL_FEATURE)
    {
        negotiated.push(WORLD_MODEL_FEATURE.to_owned());
    }
    if client_features
        .iter()
        .any(|feature| feature == LAN_DEVICE_DISCOVERY_FEATURE)
    {
        negotiated.push(LAN_DEVICE_DISCOVERY_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == LAN_DEVICE_DISCOVERY_FEATURE)
        && client_features
            .iter()
            .any(|feature| feature == LAN_RENDERER_OBSERVATION_FEATURE)
    {
        negotiated.push(LAN_RENDERER_OBSERVATION_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == SAGE_PEER_DISCOVERY_FEATURE)
    {
        negotiated.push(SAGE_PEER_DISCOVERY_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == SAGE_PEER_DISCOVERY_FEATURE)
        && client_features
            .iter()
            .any(|feature| feature == SAGE_PEER_PAIRING_FEATURE)
    {
        negotiated.push(SAGE_PEER_PAIRING_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == APPLICATION_CONTROL_FEATURE)
    {
        negotiated.push(APPLICATION_CONTROL_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == APPLICATION_TEXT_ENTRY_FEATURE)
    {
        negotiated.push(APPLICATION_TEXT_ENTRY_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == APPLICATION_EDITING_FEATURE)
    {
        negotiated.push(APPLICATION_EDITING_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && client_features
            .iter()
            .any(|feature| feature == APPLICATION_WINDOW_FEATURE)
    {
        negotiated.push(APPLICATION_WINDOW_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features.iter().any(|feature| feature == APPLICATION_CLOSE_FEATURE)
    {
        negotiated.push(APPLICATION_CLOSE_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == PROCEDURE_EXECUTION_FEATURE)
        && client_features
            .iter()
            .any(|feature| feature == APPLICATION_CONTROL_FEATURE)
        && client_features
            .iter()
            .any(|feature| feature == WORLD_MODEL_FEATURE)
    {
        negotiated.push(PROCEDURE_EXECUTION_FEATURE.to_owned());
    }
    if client_kind == wire::ClientKind::Macos as i32
        && cfg!(target_os = "macos")
        && client_features
            .iter()
            .any(|feature| feature == NATIVE_FILE_STREAM_FEATURE)
        && negotiated
            .iter()
            .any(|feature| feature == PROCEDURE_EXECUTION_FEATURE)
    {
        negotiated.push(NATIVE_FILE_STREAM_FEATURE.to_owned());
    }
    negotiated.sort();
    negotiated
}

fn runtime_build_feature() -> String {
    format!(
        "runtime_build_v1.{}",
        option_env!("SAGE_BUILD_ID").unwrap_or("source_development")
    )
}

#[cfg(test)]
#[test]
fn runtime_build_negotiation_accepts_only_this_exact_native_package() {
    let expected = runtime_build_feature();
    let native = wire::ClientKind::Macos as i32;
    assert_eq!(
        negotiate_features(native, std::slice::from_ref(&expected)),
        if cfg!(target_os = "macos") {
            vec![expected.clone()]
        } else {
            vec![]
        }
    );
    assert!(negotiate_features(native, &["runtime_build_v1.old_package".into()]).is_empty());
    assert!(negotiate_features(wire::ClientKind::Browser as i32, &[expected]).is_empty());
}

pub async fn serve(
    core: Arc<SageCore>,
    endpoint: IpcEndpoint,
    authenticator: Arc<IpcAuthenticator>,
) -> CoreResult<()> {
    match endpoint {
        #[cfg(unix)]
        IpcEndpoint::UnixSocket(path) => {
            use std::os::unix::fs::{FileTypeExt, PermissionsExt};

            if tokio::fs::try_exists(&path).await? {
                let metadata = tokio::fs::symlink_metadata(&path).await?;
                if !metadata.file_type().is_socket() {
                    return Err(CoreError::Protocol(format!(
                        "refusing to replace non-socket IPC path {}",
                        path.display()
                    )));
                }
                match tokio::net::UnixStream::connect(&path).await {
                    Ok(_) => {
                        return Err(CoreError::Protocol(
                            "another SAGE Core instance is already serving this socket".into(),
                        ));
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                        ) =>
                    {
                        tokio::fs::remove_file(&path).await?;
                    }
                    Err(error) => return Err(CoreError::Io(error)),
                }
            }
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let listener = tokio::net::UnixListener::bind(&path)?;
            tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await?;
            tracing::info!(path = %path.display(), "SAGE Core IPC ready");
            loop {
                let (stream, _) = listener.accept().await?;
                // The socket is owner-only; additionally bind acceptance to the
                // owning OS user rather than trusting a role string alone.
                let owner = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&path)?);
                if stream.peer_cred()?.uid() != owner {
                    continue;
                }
                let core = Arc::clone(&core);
                let authenticator = Arc::clone(&authenticator);
                tokio::spawn(async move {
                    if let Err(error) = handle_connection(stream, core, authenticator).await {
                        tracing::warn!(error = %error, "local IPC connection closed");
                    }
                });
            }
        }
    }
}

async fn handle_connection<S>(
    stream: S,
    core: Arc<SageCore>,
    authenticator: Arc<IpcAuthenticator>,
) -> CoreResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut server_nonce = vec![0_u8; 32];
    getrandom::fill(&mut server_nonce)
        .map_err(|error| CoreError::Protocol(format!("secure randomness failed: {error}")))?;
    let instance_id = Uuid::new_v4().to_string();
    let mut sequence = 1_u64;
    timeout(
        HANDSHAKE_TIMEOUT,
        write_frame(
            &mut writer,
            &frame(
                sequence,
                wire::frame::Payload::ServerChallenge(wire::ServerChallenge {
                    nonce: server_nonce.clone(),
                    minimum_protocol_version: PROTOCOL_VERSION,
                    maximum_protocol_version: PROTOCOL_VERSION,
                    core_instance_id: instance_id,
                    supported_features: vec![
                        crate::application_context::FEATURE.into(),
                        crate::screen_formula::FEATURE.into(),
                        crate::screen_diagram::FEATURE.into(),
                        crate::application_menu::FEATURE.into(),
                        crate::document_image::FEATURE.into(),
                        crate::editor_line_wrap::FEATURE.into(),
                        crate::screenshot_request::FEATURE.into(),
                        crate::application_capabilities::FEATURE.into(),
                        APPLICATION_CONTROL_FEATURE.into(),
                        APPLICATION_TEXT_ENTRY_FEATURE.into(),
                        APPLICATION_EDITING_FEATURE.into(),
                        APPLICATION_WINDOW_FEATURE.into(),
                        APPLICATION_CLOSE_FEATURE.into(),
                        APPLICATION_ACTIVATION_FEATURE.into(),
                        APPLICATION_TOGGLE_FEATURE.into(),
                        NATIVE_FILE_STREAM_FEATURE.into(),
                        PROCEDURE_EXECUTION_FEATURE.into(),
                        WORLD_MODEL_FEATURE.into(),
                        LAN_DEVICE_DISCOVERY_FEATURE.into(),
                        LAN_RENDERER_OBSERVATION_FEATURE.into(),
                        SAGE_PEER_DISCOVERY_FEATURE.into(),
                        SAGE_PEER_PAIRING_FEATURE.into(),
                        DIRECT_COMPANION_PAIRING_FEATURE.into(),
                        crate::companion_sessions::RECONNECT_FEATURE.into(),
                        DEVICE_DIRECTORY_FEATURE.into(),
                        crate::companion_sessions::FEATURE.into(),
                        MODEL_CONFIGURATION_FEATURE.into(),
                        SETUP_CHECKS_FEATURE.into(),
                        SETUP_CANCELLATION_FEATURE.into(),
                        BROWSER_TAB_OPENING_FEATURE.into(),
                        crate::browser_form::FEATURE.into(),
                        crate::workspace_capture::BROWSER_FEATURE.into(),
                        crate::browser_download::FEATURE.into(),
                        crate::browser_download::HISTORY_FEATURE.into(),
                        crate::browser_download::FILTER_FEATURE.into(),
                        NATIVE_READINESS_FEATURE.into(),
                        APPLICATION_INSPECTION_FEATURE.into(),
                        crate::workspace_capture::NATIVE_FEATURE.into(),
                        crate::file_activity::FEATURE.into(),
                        crate::stored_data::FEATURE.into(),
                        crate::sage_preferences::NATIVE_FEATURE.into(),
                        crate::conversation_navigation::FEATURE.into(),
                        crate::share_reference::FEATURE.into(),
                        crate::airdrop::FEATURE.into(),
                        crate::local_item_open::FEATURE.into(),
                        crate::pdf_navigation::FEATURE.into(),
                        crate::editor_watch::FEATURE.into(),
                        crate::pdf_navigation::PASSAGE_FEATURE.into(),
                        crate::pdf_navigation::SCAN_FEATURE.into(),
                        crate::finder_selection::FEATURE.into(),
                        runtime_build_feature(),
                    ],
                }),
            ),
        ),
    )
    .await
    .map_err(|_| CoreError::AuthenticationFailed)??;

    let authentication = timeout(HANDSHAKE_TIMEOUT, read_frame(&mut reader))
        .await
        .map_err(|_| CoreError::AuthenticationFailed)??;
    if authentication.protocol_version != PROTOCOL_VERSION {
        return Err(CoreError::AuthenticationFailed);
    }
    let wire::frame::Payload::ClientAuthenticate(client) = authentication
        .payload
        .ok_or(CoreError::AuthenticationFailed)?
    else {
        return Err(CoreError::AuthenticationFailed);
    };
    authenticator.verify_with_features(
        &server_nonce,
        &client.client_nonce,
        FeatureAuthentication {
            protocol_version: authentication.protocol_version,
            client_kind: client.client_kind,
            client_version: &client.client_version,
            features: &client.supported_features,
        },
        &client.proof,
    )?;
    let negotiated_features = negotiate_features(client.client_kind, &client.supported_features);
    sequence += 1;
    let session_id = Uuid::new_v4().to_string();
    timeout(
        HANDSHAKE_TIMEOUT,
        write_frame(
            &mut writer,
            &frame(
                sequence,
                wire::frame::Payload::AuthenticationResult(wire::AuthenticationResult {
                    accepted: true,
                    session_id: session_id.clone(),
                    error_code: String::new(),
                    message: "authenticated".into(),
                    server_proof: authenticator
                        .server_proof_with_features(
                            client.client_kind,
                            &client.proof,
                            &session_id,
                            &negotiated_features,
                        )?
                        .to_vec(),
                    negotiated_features: negotiated_features.clone(),
                }),
            ),
        ),
    )
    .await
    .map_err(|_| CoreError::AuthenticationFailed)??;

    let mut outbound =
        super::writer::OutboundWriter::new(writer, sequence, core.clone(), session_id.clone());
    use super::writer::Lane;
    let mut event_receiver = core.events().subscribe();
    let (adapter_sender, mut adapter_receiver) = tokio::sync::mpsc::channel(16);
    let (cancel_sender, mut cancel_receiver) = tokio::sync::mpsc::channel(128);
    let (terminate_sender, mut terminate_receiver) = tokio::sync::watch::channel(false);
    let is_browser = client.client_kind == wire::ClientKind::Browser as i32;
    let mut received_sequence = authentication.sequence;
    let mut request_ids = std::collections::HashSet::new();
    let (command_responses, mut response_receiver) = tokio::sync::mpsc::channel(16);
    let dispatcher = super::dispatch::CommandDispatcher::new(core.clone(), command_responses);
    if negotiated_features.iter().any(|feature|feature==crate::companion_sessions::FEATURE) {dispatcher.enable_companions();}
    // read_exact is not cancellation-safe. A dedicated reader retains partial
    // frames while adapter responses or UI events are being written.
    let (frames_sender, mut frames_receiver) = tokio::sync::mpsc::channel(4);
    let reader_task = tokio::spawn(async move {
        loop {
            let incoming = read_frame(&mut reader).await;
            let failed = incoming.is_err();
            if frames_sender.send(incoming).await.is_err() || failed {
                break;
            }
        }
    });
    let result=async {
    loop {
        tokio::select! {
            result = outbound.finished() => { return result; }
            incoming = frames_receiver.recv() => {
                let incoming = incoming.ok_or_else(||CoreError::Protocol("IPC reader disconnected".into()))??;
                if incoming.sequence <= received_sequence { return Err(CoreError::Protocol("Replayed IPC frame".into())); }
                received_sequence=incoming.sequence;
                if incoming.protocol_version != PROTOCOL_VERSION {
                    return Err(CoreError::Protocol("protocol version changed within a session".into()));
                }
                if let Some(wire::frame::Payload::UiCommand(ref command)) = incoming.payload {
                    let identity = parse_uuid(&command.request_id, "request_id")?;
                    let fresh = request_ids.insert(identity);
                    let submission = matches!(command.command, Some(wire::ui_command::Command::SubmitTask(_)));
                    if (!fresh && !submission) || request_ids.len() > 65_536 {
                        return Err(CoreError::Protocol("Replayed or excessive UI requests".into()));
                    }
                }
                match incoming.payload.as_ref() {
                    Some(wire::frame::Payload::AdapterHello(hello))=>{
                        if hello.cancellation_protocol > 1 { return Err(CoreError::Protocol("Unsupported adapter cancellation protocol".into())); }
                        core.adapters.register(&hello.domain,&session_id,client.client_kind,crate::execution::bridge::AdapterEndpoint {
                            requests: adapter_sender.clone(), cancellations: (hello.cancellation_protocol == 1).then(||cancel_sender.clone()), terminate: terminate_sender.clone(),
                        },&negotiated_features).await?;
                        continue;
                    },
                    Some(wire::frame::Payload::AdapterResult(response))=>{
                        if let Some(late) = core.adapters.complete(&session_id,response.clone()).await? { core.record_late_adapter_result(late).await?; }
                        continue;
                    },
                    Some(wire::frame::Payload::AdapterCancelAcknowledged(ack))=>{
                        if let Some(binding) = core.adapters.acknowledge_cancel(&session_id,&ack.request_id)? { core.worker_received_cancellation(ack.request_id.clone(),binding).await?; }
                        continue;
                    },
                    Some(wire::frame::Payload::Ping(_))=>{},
                    _ if is_browser=>return Err(CoreError::Protocol("Browser sessions cannot issue UI commands.".into())),
                    _=>{},
                }
                if let Some(wire::frame::Payload::UiCommand(command)) = incoming.payload {
                    let request_id = command.request_id.clone();
                    let report_feature = match command.command.as_ref() {
                        Some(wire::ui_command::Command::ReadFileActivity(_)) => Some(crate::file_activity::FEATURE),
                        Some(wire::ui_command::Command::ReadStoredData(_)) => Some(crate::stored_data::FEATURE),
                        _ => None,
                    };
                    if let Some(required) = report_feature
                        && !negotiated_features.iter().any(|feature| feature==required) {
                        outbound.enqueue(wire::frame::Payload::CoreEvent(error_event(request_id,
                            CoreError::Protocol(format!("Client did not negotiate {required}")))),Lane::Control)?;
                        continue;
                    }
                    if matches!(command.command,Some(wire::ui_command::Command::CompanionCommand(_)))
                        && !negotiated_features.iter().any(|feature|feature==crate::companion_sessions::FEATURE) {
                        outbound.enqueue(wire::frame::Payload::CoreEvent(error_event(request_id,
                            CoreError::Protocol("Client did not negotiate companion_sessions_v1".into()))),Lane::Control)?;
                        continue;
                    }
                    if matches!(command.command.as_ref(), Some(wire::ui_command::Command::WorldModelCommand(command)) if command.operation == "cancel_setup_check")
                        && !negotiated_features.iter().any(|feature| feature == SETUP_CANCELLATION_FEATURE) {
                        outbound.enqueue(wire::frame::Payload::CoreEvent(error_event(request_id,
                            CoreError::Protocol("Client did not negotiate setup_checks_v2".into()))), Lane::Control)?;
                        continue;
                    }
                    if requires_setup_checks(&command) && !negotiated_features.iter().any(|feature|feature==SETUP_CHECKS_FEATURE || feature==SETUP_CANCELLATION_FEATURE) {
                        outbound.enqueue(wire::frame::Payload::CoreEvent(error_event(request_id,
                            CoreError::Protocol("Client did not negotiate setup_checks_v1".into()))), Lane::Control)?;
                        continue;
                    }
                    if matches!(command.command, Some(wire::ui_command::Command::ModelConfigurationCommand(_)))
                        && !negotiated_features.iter().any(|feature| feature == MODEL_CONFIGURATION_FEATURE) {
                        outbound.enqueue(wire::frame::Payload::CoreEvent(error_event(request_id,
                            CoreError::Protocol("Client did not negotiate model_configuration_v1".into()))), Lane::Control)?;
                        continue;
                    }
                    if requires_sage_peer_discovery_feature(&command)
                        && !negotiated_features
                        .iter()
                        .any(|feature| feature == SAGE_PEER_DISCOVERY_FEATURE)
                    {
                        outbound.enqueue(
                            wire::frame::Payload::CoreEvent(error_event(
                                request_id,
                                CoreError::Protocol(
                                    "Client did not negotiate sage_peer_discovery_v1".into(),
                                ),
                            )),
                            super::writer::Lane::Control,
                        )?;
                        continue;
                    }
                    if matches!(command.command,Some(wire::ui_command::Command::DeviceDirectoryCommand(_)))
                        && !negotiated_features.iter().any(|feature|feature==DEVICE_DIRECTORY_FEATURE)
                    {
                        outbound.enqueue(wire::frame::Payload::CoreEvent(error_event(request_id,
                            CoreError::Protocol("Client did not negotiate device_directory_v1".into()))),Lane::Control)?;
                        continue;
                    }
                    if requires_sage_peer_pairing_feature(&command)
                        && !negotiated_features
                            .iter()
                            .any(|feature| feature == SAGE_PEER_PAIRING_FEATURE)
                    {
                        outbound.enqueue(
                            wire::frame::Payload::CoreEvent(error_event(
                                request_id,
                                CoreError::Protocol(
                                    "Client did not negotiate sage_peer_pairing_v1".into(),
                                ),
                            )),
                            super::writer::Lane::Control,
                        )?;
                        continue;
                    }
                    if requires_direct_companion_pairing(&command)
                        && !negotiated_features.iter().any(|feature|feature==DIRECT_COMPANION_PAIRING_FEATURE)
                    {
                        outbound.enqueue(wire::frame::Payload::CoreEvent(error_event(request_id,
                            CoreError::Protocol("Client did not negotiate companion_direct_pairing_v1".into()))),Lane::Control)?;
                        continue;
                    }
                    if requires_companion_reconnect(&command)
                        && !negotiated_features.iter().any(|feature| feature == crate::companion_sessions::RECONNECT_FEATURE)
                    {
                        outbound.enqueue(wire::frame::Payload::CoreEvent(error_event(request_id,
                            CoreError::Protocol("Client did not negotiate companion_reconnect_v1".into()))), Lane::Control)?;
                        continue;
                    }
                    if let Some(wire::ui_command::Command::PeerCommand(peer)) =
                        command.command.as_ref()
                    {
                        match peer.command.as_ref() {
                            Some(wire::peer_command::Command::StopReconnectListener(stop)) => {
                                let result = parse_uuid(&stop.listener_id, "companion listener_id")
                                    .and_then(|id| dispatcher.stop_companion_listener(id));
                                if let Err(error) = result {
                                    outbound.enqueue(
                                        wire::frame::Payload::CoreEvent(error_event(request_id, error)),
                                        Lane::Control,
                                    )?;
                                }
                                continue;
                            }
                            Some(wire::peer_command::Command::Confirmation(confirmation)) => {
                                let challenge_id = parse_uuid(
                                    &confirmation.challenge_id,
                                    "peer confirmation challenge_id",
                                );
                                let resolved = challenge_id.is_ok_and(|id| {
                                    dispatcher.resolve_peer_confirmation(id, confirmation.approved)
                                });
                                if !resolved {
                                    outbound.enqueue(
                                        wire::frame::Payload::CoreEvent(error_event(
                                            request_id,
                                            CoreError::InvalidAction(
                                                "That peer confirmation is expired or already used".into(),
                                            ),
                                        )),
                                        super::writer::Lane::Control,
                                    )?;
                                }
                                continue;
                            }
                            Some(wire::peer_command::Command::Cancel(cancel)) => {
                                let result = async {
                                    let operation_id = parse_uuid(
                                        &cancel.operation_id,
                                        "peer pairing operation_id",
                                    )?;
                                    let invitation_id =
                                        dispatcher.cancel_peer_operation(operation_id)?;
                                    if let Some(invitation_id) = invitation_id {
                                        core.cancel_peer_pairing_invitation(invitation_id).await;
                                    }
                                    Ok::<(), CoreError>(())
                                }
                                .await;
                                if let Err(error) = result {
                                    outbound.enqueue(
                                        wire::frame::Payload::CoreEvent(error_event(request_id, error)),
                                        super::writer::Lane::Control,
                                    )?;
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if matches!(
                        command.command,
                        Some(wire::ui_command::Command::WorldModelCommand(_))
                    ) && !negotiated_features
                        .iter()
                        .any(|feature| feature == WORLD_MODEL_FEATURE)
                    {
                        outbound.enqueue(
                            wire::frame::Payload::CoreEvent(error_event(
                                request_id,
                                CoreError::Protocol(
                                    "Client did not negotiate world_model_v1".into(),
                                ),
                            )),
                            super::writer::Lane::Control,
                        )?;
                        continue;
                    }
                    let requests_procedure_execution = matches!(
                        command.command.as_ref(),
                        Some(wire::ui_command::Command::WorldModelCommand(world_model))
                            if requires_procedure_execution_feature(&world_model.operation)
                    );
                    if requests_procedure_execution
                        && !negotiated_features
                            .iter()
                            .any(|feature| feature == PROCEDURE_EXECUTION_FEATURE)
                    {
                        outbound.enqueue(
                            wire::frame::Payload::CoreEvent(error_event(
                                request_id,
                                CoreError::Protocol(
                                    "Client did not negotiate procedure_execution_v1".into(),
                                ),
                            )),
                            super::writer::Lane::Control,
                        )?;
                        continue;
                    }
                    let requests_native_file_stream = matches!(
                        command.command.as_ref(),
                        Some(wire::ui_command::Command::WorldModelCommand(world_model))
                            if requires_native_file_stream_feature(&world_model.operation)
                    );
                    if requests_native_file_stream
                        && !negotiated_features
                            .iter()
                            .any(|feature| feature == NATIVE_FILE_STREAM_FEATURE)
                    {
                        outbound.enqueue(
                            wire::frame::Payload::CoreEvent(error_event(
                                request_id,
                                CoreError::Protocol(
                                    "Client did not negotiate native_file_stream_v1".into(),
                                ),
                            )),
                            super::writer::Lane::Control,
                        )?;
                        continue;
                    }
                    let requests_lan_device_discovery = matches!(
                        command.command.as_ref(),
                        Some(wire::ui_command::Command::WorldModelCommand(world_model))
                            if requires_lan_device_discovery_feature(&world_model.operation)
                    );
                    if requests_lan_device_discovery
                        && !negotiated_features
                            .iter()
                            .any(|feature| feature == LAN_DEVICE_DISCOVERY_FEATURE)
                    {
                        outbound.enqueue(
                            wire::frame::Payload::CoreEvent(error_event(
                                request_id,
                                CoreError::Protocol(
                                    "Client did not negotiate lan_device_discovery_v1".into(),
                                ),
                            )),
                            super::writer::Lane::Control,
                        )?;
                        continue;
                    }
                    let requests_lan_renderer_observation = matches!(
                        command.command.as_ref(),
                        Some(wire::ui_command::Command::WorldModelCommand(world_model))
                            if requires_lan_renderer_observation_feature(&world_model.operation)
                    );
                    if requests_lan_renderer_observation
                        && !negotiated_lan_renderer_observation(&negotiated_features)
                    {
                        outbound.enqueue(
                            wire::frame::Payload::CoreEvent(error_event(
                                request_id,
                                CoreError::Protocol(
                                    "Client did not negotiate lan_renderer_observation_v1 with lan_device_discovery_v1".into(),
                                ),
                            )),
                            super::writer::Lane::Control,
                        )?;
                        continue;
                    }
                    if let Err(error) = dispatcher.enqueue(command) {
                        outbound.enqueue(wire::frame::Payload::CoreEvent(error_event(request_id, error)), Lane::Control)?;
                    }
                    continue;
                }
                if let Some(response) = handle_frame(&core, incoming).await {
                    outbound.enqueue(response, Lane::Control)?;
                }
            }
            response = response_receiver.recv() => {
                if let Some(response) = response {
                    outbound.enqueue(response, Lane::Control)?;
                }
            }
            request = adapter_receiver.recv() => {
                if let Some(request)=request {
                    if core.adapters.is_pending(&session_id,&request.request_id) {
                        outbound.enqueue(wire::frame::Payload::AdapterRequest(Box::new(request)), Lane::Regular)?;
                    } else if let Some(late) = core.adapters.cancelled_before_send(&session_id,&request.request_id)? {
                        core.record_late_adapter_result(late).await?;
                    }
                }
            }
            cancel = cancel_receiver.recv() => {
                if let Some(cancel) = cancel { outbound.enqueue(wire::frame::Payload::AdapterCancel(cancel), Lane::Control)?; }
            }
            _ = terminate_receiver.changed() => {
                if *terminate_receiver.borrow() { return Err(CoreError::Protocol("Adapter cancellation capacity exhausted; reconnect to reconcile unfinished effects".into())); }
            }
            event = event_receiver.recv(), if !is_browser => {
                match event {
                    Ok(event) => {
                        if let CoreEventKind::EditorGuidance { worker_session, .. } = &event.kind
                            && worker_session != &session_id
                        {
                            continue;
                        }
                        outbound.enqueue(wire::frame::Payload::CoreEvent(event_to_wire(event)), Lane::Regular)?;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let snapshot = core.snapshot(false).await;
                        outbound.enqueue(wire::frame::Payload::CoreEvent(snapshot_event(snapshot)), Lane::Regular)?;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        }
    }
    }.await;
    reader_task.abort();
    drop(outbound);
    drop(dispatcher);
    core.adapters.disconnect(&session_id).await;
    let _ = core.native_adapter_disconnected(&session_id);
    result
}

async fn handle_frame(core: &Arc<SageCore>, incoming: wire::Frame) -> Option<wire::frame::Payload> {
    match incoming.payload {
        Some(wire::frame::Payload::Ping(ping)) => {
            Some(wire::frame::Payload::Pong(wire::Pong { value: ping.value }))
        }
        Some(wire::frame::Payload::UiCommand(command)) => {
            let request_id = command.request_id.clone();
            let result = handle_command(core, command).await;
            match result {
                Ok(Some(event)) => Some(wire::frame::Payload::CoreEvent(event)),
                Ok(None) => None,
                Err(error) => Some(wire::frame::Payload::CoreEvent(error_event(
                    request_id, error,
                ))),
            }
        }
        _ => Some(wire::frame::Payload::CoreEvent(error_event(
            String::new(),
            CoreError::Protocol("unexpected frame after authentication".into()),
        ))),
    }
}

/// Enrich an already delivered grammar preview. The dispatcher may drop this
/// future at any point; this path must never perform a durable transition.
pub(super) async fn prepare_preview(
    core: &Arc<SageCore>,
    input: &wire::UpdateIntent,
    mut event: wire::CoreEvent,
) -> Option<wire::CoreEvent> {
    let Some(wire::core_event::Event::IntentPreview(preview)) = &mut event.event else {
        return None;
    };
    let scopes = input
        .folder_roots
        .iter()
        .map(|root| crate::contracts::ResourceScope {
            root: root.into(),
            effects: std::collections::BTreeSet::from([crate::contracts::Effect::Read]),
        })
        .collect::<Vec<_>>();
    let intent = crate::intent::preparation(&input.text, &scopes);
    let is_browser_intent = intent.as_ref().is_some_and(|intent| {
        intent
            .steps
            .iter()
            .any(|step| matches!(step.action, crate::domain::Action::OpenBrowserTab { .. }))
    });
    let can_suggest = !input.voice_input
        && preview.status != "unavailable"
        && crate::screen_formula::requested(&input.text).is_none()
        && !crate::screen_diagram::requested(&input.text)
        && crate::application_menu::requested(&input.text).is_none()
        && crate::document_image::requested(&input.text).is_none()
        && crate::editor_line_wrap::requested(&input.text).is_none()
        && (crate::context::should_capture_live_reference(&input.text, false, false)
            || crate::session_restore::starting_setup_name(&input.text).is_some());
    if !matches!(preview.status.as_str(), "ready" | "preparing")
        && !can_suggest
        && !is_browser_intent
    {
        return None;
    }
    let prediction = async {
        if !can_suggest {
            return None;
        }
        match timeout(
            Duration::from_secs(2),
            core.contextual_routine_suggestion(&input.text),
        )
        .await
        {
            Ok(Ok(suggestion)) => suggestion,
            Err(_) | Ok(Err(_)) => None,
        }
    };
    #[cfg(target_os = "macos")]
    if input.voice_input
        && let Some((streamed_intent, prefix)) =
            crate::intent::streamed_action_prefix(&input.text, &scopes)
        && let Some(crate::domain::Action::ReadFile { path, .. }) =
            streamed_intent.steps.first().map(|step| &step.action)
    {
        let path = path.clone();
        match timeout(
            Duration::from_secs(2),
            core.prepare_streamed_file_read(&path, &scopes),
        )
        .await
        {
            Ok(Ok(())) => {
                preview.status = "prepared".into();
                preview.streamed_prefix = prefix;
                preview.detail = "This file is in a selected read folder. Sage will read it while you finish speaking, then wait before starting another step.".into();
            }
            Err(_) | Ok(Err(CoreError::Busy(_) | CoreError::Timeout(_))) => {
                preview.status = "preparing".into();
                preview.detail = "The file check is taking longer than expected. Send to retry; nothing has been read yet.".into();
            }
            Ok(Err(_)) => {
                preview.status = "unavailable".into();
                preview.detail = "Sage can start this read while you speak only when the file is inside a selected read folder. Nothing has been read yet.".into();
            }
        }
        event.event_id = Uuid::new_v4().to_string();
        event.occurred_at_unix_ms = Utc::now().timestamp_millis();
        return Some(event);
    }
    let Some(intent) = intent else {
        let suggestion = prediction.await?;
        preview.routine_suggestions = suggestion.requests;
        preview.routine_suggestion_detail = suggestion.detail;
        if preview.steps.is_empty() {
            preview.status = "suggested".into();
            preview.detail =
                "Choose a request to place it in the composer. Nothing has been submitted.".into();
        }
        event.event_id = Uuid::new_v4().to_string();
        event.occurred_at_unix_ms = Utc::now().timestamp_millis();
        return Some(event);
    };
    let (applications, suggestion) = tokio::join!(
        timeout(
            Duration::from_secs(2),
            core.prepare_intent_applications(&intent),
        ),
        prediction,
    );
    if let Some(suggestion) = suggestion {
        preview.routine_suggestions = suggestion.requests;
        preview.routine_suggestion_detail = suggestion.detail;
    }
    match applications {
        Ok(Ok(None)) => {
            preview.steps.clear();
            preview.compiled_locally = false;
            preview.streamed_prefix.clear();
            preview.status = "listening".into();
            preview.detail.clear();
        }
        Ok(Ok(Some(0))) if preview.routine_suggestions.is_empty() => return None,
        Ok(Ok(Some(0))) => {}
        Ok(Ok(Some(count))) => {
            let located = if count == 1 {
                "The app is located.".into()
            } else {
                format!("{count} apps are located.")
            };
            let requires_browser_tab_verification = intent
                .steps
                .iter()
                .any(|step| matches!(step.action, crate::domain::Action::OpenBrowserTab { .. }));
            let browser_ready = if requires_browser_tab_verification {
                match timeout(Duration::from_secs(2), core.current_availability()).await {
                    Ok(availability) => Some(availability.browser_tab_opening),
                    Err(_) => None,
                }
            } else {
                Some(true)
            };
            match browser_ready {
                Some(false) => {
                    preview.status = "unavailable".into();
                    preview.detail = unavailable_intent_detail(&intent, false).into();
                }
                None => {
                    preview.status = "preparing".into();
                    preview.detail = "Sage could not confirm browser verification readiness. No URL has been sent; send again to retry the readiness check.".into();
                }
                Some(true) => {
                    preview.status = "prepared".into();
                    preview.detail = if preview.compiled_locally {
                        format!(
                            "{located} Send when ready. Access and app identity are checked before opening."
                        )
                    } else {
                        format!(
                            "{located} Finish your request and send when ready. Nothing has opened."
                        )
                    };
                    #[cfg(target_os = "macos")]
                    if input.voice_input
                        && count == 1
                        && let Some((prefix_intent, prefix)) =
                            crate::intent::streamed_action_prefix(&input.text, &scopes)
                        && matches!(
                            prefix_intent.steps.first().map(|step| &step.action),
                            Some(crate::domain::Action::OpenApplication { .. })
                        )
                        && prefix_intent.steps.first().map(|step| &step.action)
                            == intent.steps.first().map(|step| &step.action)
                    {
                        preview.streamed_prefix = prefix.clone();
                        preview.detail = format!(
                            "{located} Sage can request approval for “{prefix}” while you finish speaking. The app will open only after you approve."
                        );
                    }
                }
            }
        }
        Err(_) | Ok(Err(CoreError::Busy(_) | CoreError::Timeout(_))) => {
            preview.status = "preparing".into();
            preview.detail = if is_browser_intent {
                "Sage could not confirm Chrome and tab-verification readiness. No URL has been sent; send again to retry.".into()
            } else {
                "App preparation did not finish. You can send your request to retry.".into()
            };
        }
        Ok(Err(_)) => {
            preview.status = "unavailable".into();
            preview.detail = if is_browser_intent {
                "Sage could not prepare Chrome for a verified new tab. No URL was sent. Check that Chrome is installed and the native client is connected, then retry.".into()
            } else {
                "An app could not be located or verified. Check that it is installed and connected, then send to retry.".into()
            };
        }
    }
    event.event_id = Uuid::new_v4().to_string();
    event.occurred_at_unix_ms = Utc::now().timestamp_millis();
    Some(event)
}

pub(super) async fn handle_dispatch_command(
    core: &Arc<SageCore>,
    mut command: wire::UiCommand,
    peer_session: &Arc<PeerIpcSession>,
) -> CoreResult<Option<wire::CoreEvent>> {
    if let Some(wire::ui_command::Command::CompanionCommand(request))=command.command.as_ref() {
        let request_id=Uuid::parse_str(&command.request_id).map_err(|_|CoreError::Protocol("Invalid companion request identity".into()))?;
        let value=core.companion_sessions.command(core,peer_session.owner_id(),request_id,&request.json).await?;
        return Ok(Some(crate::companion_sessions::response_event(command.request_id,value)));
    }
    let Some(wire::ui_command::Command::PeerCommand(peer)) = command.command.as_mut() else {
        return handle_command(core, command).await;
    };
    let request_id = command.request_id.clone();
    match peer.command.as_mut() {
        Some(wire::peer_command::Command::StartReconnectListener(request)) => {
            let interface = parse_peer_interface(&request.interface_ipv4)?;
            core.companion_sessions.start_listener(
                core, peer_session.companion_owner(), request_id, interface
            ).await?;
            Ok(None)
        }
        Some(wire::peer_command::Command::CreateInvitation(request)) => {
            create_peer_invitation(core, request, peer_session, request_id).await?;
            Ok(None)
        }
        Some(wire::peer_command::Command::JoinInvitation(request)) => {
            let result = join_peer_invitation(core, request, peer_session, request_id).await;
            request.qr_payload.zeroize();
            result?;
            Ok(None)
        }
        _ => handle_command(core, command).await,
    }
}

fn peer_pairing_state(operation_id: Uuid, phase: &str, detail: &str) -> wire::PeerPairingState {
    wire::PeerPairingState {
        operation_id: operation_id.to_string(),
        phase: phase.into(),
        invitation_id: String::new(),
        qr_payload: String::new(),
        peer_id: Vec::new(),
        authentication_code: String::new(),
        expires_at_unix_ms: 0,
        detail: detail.into(),
        challenge_id: String::new(),
        request_id: String::new(),
    }
}

fn peer_identity_bytes(identity: sage_peer::PublicPeerIdentity) -> [u8; 32] {
    *identity.peer_id().as_bytes()
}

fn parse_peer_interface(value: &str) -> CoreResult<Option<std::net::Ipv4Addr>> {
    if value.len() > 15 {
        return Err(CoreError::InvalidAction(
            "Peer interface address is outside its bound".into(),
        ));
    }
    if value.is_empty() {
        return Ok(None);
    }
    let address = value.parse::<std::net::Ipv4Addr>().map_err(|_| {
        CoreError::InvalidAction("Peer interface must be a canonical local IPv4 address".into())
    })?;
    if address.to_string() != value {
        return Err(CoreError::InvalidAction(
            "Peer interface must be a canonical local IPv4 address".into(),
        ));
    }
    Ok(Some(address))
}

async fn create_peer_invitation(
    core: &Arc<SageCore>,
    request: &wire::PeerPairingInvitationRequest,
    peer_session: &Arc<PeerIpcSession>,
    request_id: String,
) -> CoreResult<()> {
    let interface = parse_peer_interface(&request.interface_ipv4)?;
    let (invitation, direct_listener) = if request.direct_companion {
        let (invitation, listener) = core.create_direct_peer_pairing_invitation(interface).await?;
        (invitation, Some(listener))
    } else {
        core.discover_peer_candidates(interface, Duration::from_millis(150)).await?;
        core.announce_peer_pairing_endpoint().await?;
        (core.create_peer_pairing_invitation().await?, None)
    };
    let operation_id = Uuid::new_v4();
    let mut cancellation = match peer_session.begin_operation(operation_id, Some(invitation.id)) {
        Ok(cancellation) => cancellation,
        Err(error) => {
            core.cancel_peer_pairing_invitation(invitation.id).await;
            return Err(error);
        }
    };
    let mut payload = invitation.qr_payload().to_owned();
    let event = wire::PeerPairingState {
        operation_id: operation_id.to_string(),
        phase: "invitation".into(),
        invitation_id: invitation.id.to_string(),
        qr_payload: payload.clone(),
        // During the invitation phase this is the local signing identity.
        // The two review phases instead show the other device's identity.
        peer_id: invitation.inviter.as_bytes().to_vec(),
        authentication_code: String::new(),
        expires_at_unix_ms: i64::try_from(
            invitation.expires_at_unix_seconds.saturating_mul(1_000),
        )
        .unwrap_or(i64::MAX),
        detail: "This QR expires shortly. Scanning it creates no device access; both devices must compare and approve the same code.".into(),
        challenge_id: String::new(),
        request_id,
    };
    payload.zeroize();
    if let Err(error) = peer_session.emit(event).await {
        peer_session.finish_operation(operation_id);
        core.cancel_peer_pairing_invitation(invitation.id).await;
        return Err(error);
    }

    let core = Arc::clone(core);
    let peer_session = Arc::clone(peer_session);
    tokio::spawn(async move {
        let confirm_session = Arc::clone(&peer_session);
        let confirm_cancellation = cancellation.clone();
        let confirm = move |identity, authentication_code| {
            let session = Arc::clone(&confirm_session);
            let cancellation = confirm_cancellation.clone();
            async move {
                session
                    .request_confirmation(
                        operation_id,
                        peer_identity_bytes(identity),
                        "confirm_code",
                        authentication_code,
                        cancellation,
                    )
                    .await
            }
        };
        let accept = async {
            match direct_listener.as_ref() {
                Some(listener) => core.accept_direct_peer_pairing(
                    listener, invitation.id, Duration::from_secs(60), confirm,
                ).await,
                None => core.accept_discovered_peer_pairing(
                    Duration::from_secs(60), confirm,
                ).await,
            }
        };
        tokio::pin!(accept);
        let result = tokio::select! {
            result = &mut accept => Some(result),
            _ = cancellation.changed() => None,
        };
        match result {
            Some(Ok(paired)) => {
                let mut state = peer_pairing_state(
                    operation_id,
                    "paired",
                    "The peer identity is trusted on this device. Pairing grants no remote resource access; future jobs need a separate scoped lease.",
                );
                state.peer_id = peer_identity_bytes(paired.outcome.trusted_peer).to_vec();
                let _ = peer_session.emit(state).await;
                if let Err(error)=peer_session.retain_companion(&core,paired).await {
                    let _=peer_session.emit(peer_pairing_state(operation_id,"paired",&format!("Trust was saved; the companion connection was not retained: {error}"))).await;
                }
            }
            Some(Err(error)) => {
                let state = peer_pairing_state(operation_id, "failed", &error.to_string());
                let _ = peer_session.emit(state).await;
                core.cancel_peer_pairing_invitation(invitation.id).await;
            }
            None => {
                core.cancel_peer_pairing_invitation(invitation.id).await;
                let state = peer_pairing_state(
                    operation_id,
                    "cancelled",
                    "Pairing was cancelled. No new trust was created.",
                );
                let _ = peer_session.emit(state).await;
            }
        }
        peer_session.finish_operation(operation_id);
    });
    Ok(())
}

async fn join_peer_invitation(
    core: &Arc<SageCore>,
    request: &wire::PeerPairingJoinRequest,
    peer_session: &Arc<PeerIpcSession>,
    request_id: String,
) -> CoreResult<()> {
    enum Invitation {
        Direct(sage_peer::DirectPairingQr),
        Discovery(sage_peer::PairingQr),
    }
    let direct = request
        .qr_payload
        .starts_with(sage_peer::DIRECT_PAIRING_PREFIX);
    if ((!direct && request.peer_id.len() != 32) || (direct && !request.peer_id.is_empty()))
        || request.qr_payload.is_empty()
        || request.qr_payload.len() > 512
    {
        return Err(CoreError::InvalidAction(
            "Use a signed direct QR or a bounded invitation with its selected discovery identity"
                .into(),
        ));
    }
    let operation_id = Uuid::new_v4();
    let mut cancellation = peer_session.begin_operation(operation_id, None)?;
    let mut qr_payload = request.qr_payload.clone();
    let (result, cancelled) = {
        let identity_cancel = cancellation.clone();
        let code_cancel = cancellation.clone();
        let pairing = async {
            let now = u64::try_from(Utc::now().timestamp())
                .map_err(|_| CoreError::Protocol("System clock is before the Unix epoch".into()))?;
            let (invitation, inviter) = if direct {
                let signed = sage_peer::DirectPairingQr::from_payload(&qr_payload, now).map_err(
                    |error| CoreError::Protocol(format!("Direct peer QR is invalid: {error}")),
                )?;
                let issuer = signed.inviter();
                (Invitation::Direct(signed), issuer)
            } else {
                let qr = sage_peer::PairingQr::from_payload(&qr_payload)
                    .map_err(|error| CoreError::Protocol(format!("Peer QR is invalid: {error}")))?;
                let issuer = qr.verified_inviter(now).map_err(|error| {
                    CoreError::Protocol(format!("Peer QR is invalid or expired: {error}"))
                })?;
                (Invitation::Discovery(qr), issuer)
            };
            let peer_id = peer_identity_bytes(inviter);
            if !direct && request.peer_id.as_slice() != peer_id {
                return Err(CoreError::AuthenticationFailed);
            }
            let mut state = peer_pairing_state(
                operation_id,
                "connecting",
                "Checking the signed invitation. Both devices must confirm the same code.",
            );
            state.peer_id = peer_id.to_vec();
            state.request_id = request_id.clone();
            peer_session.emit(state).await?;

            let identity_session = Arc::clone(peer_session);
            let identity_cancel = identity_cancel.clone();
            let code_session = Arc::clone(peer_session);
            let code_cancel = code_cancel.clone();
            let confirm_inviter = move |identity| {
                let session = Arc::clone(&identity_session);
                let cancellation = identity_cancel.clone();
                async move {
                    session
                        .request_confirmation(
                            operation_id,
                            peer_identity_bytes(identity),
                            "confirm_inviter",
                            String::new(),
                            cancellation,
                        )
                        .await
                }
            };
            let confirm_code = move |identity, authentication_code| {
                let session = Arc::clone(&code_session);
                let cancellation = code_cancel.clone();
                async move {
                    session
                        .request_confirmation(
                            operation_id,
                            peer_identity_bytes(identity),
                            "confirm_code",
                            authentication_code,
                            cancellation,
                        )
                        .await
                }
            };
            match invitation {
                Invitation::Direct(qr) => {
                    core.complete_direct_peer_pairing(
                        qr,
                        Duration::from_secs(45),
                        confirm_inviter,
                        confirm_code,
                    )
                    .await
                }
                Invitation::Discovery(qr) => {
                    let stream = core
                        .connect_discovered_peer_candidate(peer_id, Duration::from_secs(10))
                        .await?;
                    core.complete_peer_pairing_with_qr(
                        stream,
                        qr,
                        Duration::from_secs(45),
                        confirm_inviter,
                        confirm_code,
                    )
                    .await
                }
            }
        };
        tokio::pin!(pairing);
        tokio::select! {
            result = &mut pairing => (result, false),
            _ = cancellation.changed() => (
                Err(CoreError::PermissionRequired("Peer pairing was cancelled".into())),
                true,
            ),
        }
    };
    qr_payload.zeroize();
    match result {
        Ok(paired) => {
            let identity = paired.outcome.trusted_peer;
            let mut state = peer_pairing_state(
                operation_id,
                "paired",
                "The peer identity is trusted on this device. Pairing grants no remote resource access; future jobs need a separate scoped lease.",
            );
            state.peer_id = peer_identity_bytes(identity).to_vec();
            state.request_id = request_id.clone();
            peer_session.emit(state).await?;
            if let Err(error) = peer_session.retain_companion(core, paired).await {
                peer_session
                    .emit(peer_pairing_state(
                        operation_id,
                        "paired",
                        &format!(
                            "Trust was saved; the companion connection was not retained: {error}"
                        ),
                    ))
                    .await?;
            }
        }
        Err(error) => {
            let state = if cancelled {
                peer_pairing_state(
                    operation_id,
                    "cancelled",
                    "Pairing was cancelled. No new trust was created.",
                )
            } else {
                peer_pairing_state(operation_id, "failed", &error.to_string())
            };
            let mut state = state;
            state.request_id = request_id;
            peer_session.emit(state).await?;
        }
    }
    peer_session.finish_operation(operation_id);
    Ok(())
}


pub(super) async fn handle_command(
    core: &Arc<SageCore>,
    command: wire::UiCommand,
) -> CoreResult<Option<wire::CoreEvent>> {
    use wire::ui_command::Command;
    let request_id = command.request_id.clone();
    let needs_storage = match command.command.as_ref() {
        Some(
            Command::GetState(_)
            | Command::UpdateIntent(_)
            | Command::SaveProviderSettings(_)
            | Command::TestProviderConnection(_)
            | Command::PeerCommand(_)
            | Command::ModelConfigurationCommand(_),
        ) => false,
        Some(Command::ReadFileActivity(_) | Command::ReadStoredData(_)) => false,
        Some(Command::ControlTask(control))
            if control.operation == wire::control_task::Operation::Cancel as i32 =>
        {
            false
        }
        Some(Command::KnowledgeCommand(c)) if c.operation == "list" => false,
        Some(Command::WorldModelCommand(c)) if super::dispatch::is_global_stop(c) => false,
        Some(Command::WorkflowCommand(c)) if c.operation == "list" => false,
        _ => true,
    };
    if needs_storage {
        core.unlock_storage().await?;
    }
    match command
        .command
        .ok_or_else(|| CoreError::Protocol("UI command has no payload".into()))?
    {
        Command::CompanionCommand(_)=>Err(CoreError::Protocol("Companion commands require their authenticated native owner".into())),
        Command::UnlockStorage(_) => Ok(Some(snapshot_event(core.snapshot(true).await))),
        Command::ModelConfigurationCommand(configuration) => {
            handle_model_configuration(core, request_id, configuration)
                .await
                .map(Some)
        }
        Command::UpdateIntent(input) => {
            if input.text.len() > crate::intent::MAX_INTENT_BYTES || input.folder_roots.len() > 32 {
                return Err(CoreError::Protocol(
                    "Intent input exceeds its bounds".into(),
                ));
            }
            let started = std::time::Instant::now();
            let scopes = input
                .folder_roots
                .iter()
                .map(|root| crate::contracts::ResourceScope {
                    root: root.into(),
                    effects: std::collections::BTreeSet::from([crate::contracts::Effect::Read]),
                })
                .collect::<Vec<_>>();
            let intent = crate::intent::compile(&input.text, &scopes);
            let prepared_intent = crate::intent::preparation(&input.text, &scopes);
            let steps = prepared_intent
                .as_ref()
                .map(|value| value.summaries())
                .unwrap_or_default();
            let compile_micros = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
            let mut status = if intent.is_some() {
                "ready"
            } else if steps.is_empty() {
                "listening"
            } else {
                "preparing"
            };
            let mut detail = if intent.is_some() {
                "Ready to run locally. Access is checked when you send.".to_string()
            } else if !steps.is_empty() {
                "This part is understood. Waiting for the rest of your request.".to_string()
            } else {
                String::new()
            };
            if prepared_intent.as_ref().is_some_and(|intent| {
                intent.steps.iter().any(|step| {
                    matches!(
                        step.action,
                        crate::domain::Action::OpenApplication { .. }
                            | crate::domain::Action::CloseApplication { .. }
                            | crate::domain::Action::OpenUserFolder { .. }
                    )
                })
            }) {
                status = "preparing";
                detail = "Locating your apps. You can send while preparation continues.".into();
            }
            if let Some(compiled) = &prepared_intent
                && !core.intent_available(compiled).await
            {
                status = "unavailable";
                let requires_browser_open = compiled.steps.iter().any(|step| {
                    matches!(step.action, crate::domain::Action::OpenBrowserTab { .. })
                });
                let browser_tab_opening_available = !requires_browser_open
                    || (core.adapters.available("browser").await
                        && core
                            .adapters
                            .supports_feature("browser", BROWSER_TAB_OPENING_FEATURE)
                            .await);
                detail = unavailable_intent_detail(compiled, browser_tab_opening_available).into();
            }
            if input.allow_interrupt
                && let Some(reflex) = crate::intent::reflex(&input.text)
            {
                let stream_id = parse_uuid(&input.stream_id, "stream_id")?;
                if core.has_streamed_run(stream_id) || !input.active_task_id.is_empty() {
                    let operation = if reflex == crate::intent::Reflex::Stop {
                        TaskStatus::Cancelled
                    } else {
                        TaskStatus::Paused
                    };
                    if core.has_streamed_run(stream_id) {
                        core.control_streamed_task(stream_id, operation).await?;
                    } else {
                        let task_id = parse_uuid(&input.active_task_id, "active_task_id")?;
                        core.control_task(task_id, operation).await?;
                    }
                    status = if operation == TaskStatus::Cancelled {
                        "stopping"
                    } else {
                        "paused"
                    };
                    detail =
                        "Further actions are held. Already dispatched effects may still finish."
                            .into();
                }
            }
            Ok(Some(wire::CoreEvent {
                event_id: Uuid::new_v4().to_string(),
                occurred_at_unix_ms: Utc::now().timestamp_millis(),
                event: Some(wire::core_event::Event::IntentPreview(
                    wire::IntentPreview {
                        stream_id: input.stream_id,
                        revision: input.revision,
                        steps,
                        compiled_locally: intent.is_some(),
                        status: status.into(),
                        detail,
                        compile_micros,
                        streamed_prefix: String::new(),
                        routine_suggestions: Vec::new(),
                        routine_suggestion_detail: String::new(),
                    },
                )),
            }))
        }
        Command::SubmitTask(submit) => {
            crate::setup::validate_submission(&submit)?;
            let key = crate::commands::SubmissionKey::for_request(&request_id, &submit)?;
            let is_streamed_submit = submit.streamed_prefix || submit.finalize_stream;
            if (is_streamed_submit
                && (submit.source != wire::InputSource::Voice as i32
                    || submit.voice_stream_id.is_empty()
                    || submit.streamed_prefix == submit.finalize_stream
                    || !submit.supersedes_task_id.is_empty()))
                || (!is_streamed_submit && !submit.voice_stream_id.is_empty())
            {
                return Err(CoreError::Protocol(
                    "Invalid streamed voice submission fields".into(),
                ));
            }
            let voice_stream_id = if is_streamed_submit {
                Some(parse_uuid(&submit.voice_stream_id, "voice_stream_id")?)
            } else {
                None
            };
            let conversation = if submit.conversation_id.is_empty() {
                None
            } else {
                Some(parse_uuid(&submit.conversation_id, "conversation_id")?)
            };
            let resources = submit
                .resources
                .into_iter()
                .map(|scope| {
                    let effects = scope
                        .effects
                        .into_iter()
                        .map(|effect| match wire::ResourceEffect::try_from(effect) {
                            Ok(wire::ResourceEffect::Read) => Ok(crate::contracts::Effect::Read),
                            Ok(wire::ResourceEffect::Create) => {
                                Ok(crate::contracts::Effect::Create)
                            }
                            _ => Err(CoreError::PermissionRequired(
                                "Unsupported scope effect".into(),
                            )),
                        })
                        .collect::<CoreResult<std::collections::BTreeSet<_>>>()?;
                    Ok(crate::contracts::ResourceScope {
                        root: scope.root.into(),
                        effects,
                    })
                })
                .collect::<CoreResult<Vec<_>>>()?;
            let task_id = if submit.model_connection_check {
                core.submit_model_check_receipted(submit.expected_model_revision, key)
                    .await?
            } else if submit.setup_folder_check {
                core.submit_folder_check_receipted(resources, key).await?
            } else if submit.streamed_prefix {
                core.submit_streamed_prefix_receipted(
                    submit.text,
                    conversation,
                    resources,
                    key,
                    voice_stream_id.expect("validated streamed prefix"),
                )
                .await?
            } else if submit.finalize_stream {
                core.finalize_streamed_prefix_receipted(
                    voice_stream_id.expect("validated stream finalization"),
                    submit.text,
                    resources,
                    key,
                )
                .await?
            } else if submit.supersedes_task_id.is_empty() {
                core.submit_receipted(submit.text, conversation, resources, key)
                    .await?
            } else {
                core.supersede_receipted(
                    parse_uuid(&submit.supersedes_task_id, "supersedes_task_id")?,
                    submit.text,
                    conversation,
                    resources,
                    key,
                )
                .await?
            };
            Ok(Some(wire::CoreEvent {
                event_id: Uuid::new_v4().to_string(),
                occurred_at_unix_ms: Utc::now().timestamp_millis(),
                event: Some(wire::core_event::Event::TaskAccepted(wire::TaskAccepted {
                    request_id,
                    task_id: task_id.to_string(),
                })),
            }))
        }
        Command::KnowledgeCommand(command) => {
            let conversation_id=command.conversation_id.clone();
            let snapshot = core.knowledge_command(command).await?;
            Ok(Some(wire::CoreEvent {
                event_id: Uuid::new_v4().to_string(),
                occurred_at_unix_ms: Utc::now().timestamp_millis(),
                event: Some(wire::core_event::Event::KnowledgeState(
                    wire::KnowledgeState {
                        request_id, conversation_id,
                        json: serde_json::to_string(&snapshot)?,
                    },
                )),
            }))
        }
        Command::DeviceDirectoryCommand(command) => {
            let directory=core.device_directory_command(command).await?;
            Ok(Some(wire::CoreEvent {
                event_id:Uuid::new_v4().to_string(),occurred_at_unix_ms:Utc::now().timestamp_millis(),
                event:Some(wire::core_event::Event::DeviceDirectoryState(wire::DeviceDirectoryState {
                    request_id,json:serde_json::to_string(&directory)?,
                })),
            }))
        }
        Command::WorkflowCommand(command) => {
            let snapshot = core.workflow_command(command).await?;
            Ok(Some(wire::CoreEvent {
                event_id: Uuid::new_v4().to_string(),
                occurred_at_unix_ms: Utc::now().timestamp_millis(),
                event: Some(wire::core_event::Event::WorkflowState(
                    wire::WorkflowState {
                        json: serde_json::to_string(&snapshot)?,
                    },
                )),
            }))
        }
        Command::WorldModelCommand(command) => {
            if command.operation == "stop_all_tasks" {
                if !super::dispatch::is_global_stop(&command) {
                    return Err(CoreError::Protocol("Global Stop accepts no target or payload".into()));
                }
                core.stop_all_tasks().await?;
                return Ok(Some(snapshot_event(core.snapshot(true).await)));
            }
            let snapshot = core.world_model_command(command).await?;
            Ok(Some(wire::CoreEvent {
                event_id: Uuid::new_v4().to_string(),
                occurred_at_unix_ms: Utc::now().timestamp_millis(),
                event: Some(wire::core_event::Event::WorldModelState(
                    wire::WorldModelState {
                        json: serde_json::to_string(&snapshot)?,
                    },
                )),
            }))
        }
        Command::PeerCommand(command) => {
            let request = match command.command {
                Some(wire::peer_command::Command::Discover(request)) => request,
                _ => {
                    return Err(CoreError::Protocol(
                        "Peer pairing must run through its authenticated UI session".into(),
                    ));
                }
            };
            if request.interface_ipv4.len() > 15 {
                return Err(CoreError::InvalidAction(
                    "Peer discovery interface address is outside its bound".into(),
                ));
            }
            let interface = if request.interface_ipv4.is_empty() {
                None
            } else {
                let address = request
                    .interface_ipv4
                    .parse::<std::net::Ipv4Addr>()
                    .map_err(|_| {
                        CoreError::InvalidAction(
                            "Peer discovery interface must be a canonical local IPv4 address"
                                .into(),
                        )
                    })?;
                if address.to_string() != request.interface_ipv4 {
                    return Err(CoreError::InvalidAction(
                        "Peer discovery interface must be a canonical local IPv4 address".into(),
                    ));
                }
                Some(address)
            };
            let snapshot = core
                .discover_peer_candidates(
                    interface,
                    Duration::from_millis(u64::from(request.scan_duration_ms)),
                )
                .await?;
            let candidates = snapshot
                .candidates
                .into_iter()
                .map(|candidate| wire::PeerDiscoveryCandidate {
                    peer_id: candidate.peer_id.to_vec(),
                    pairing_address: candidate.pairing_address.to_string(),
                    expires_at_unix_ms: i64::try_from(
                        candidate.expires_at_unix_seconds.saturating_mul(1_000),
                    )
                    .unwrap_or(i64::MAX),
                })
                .collect();
            Ok(Some(wire::CoreEvent {
                event_id: Uuid::new_v4().to_string(),
                occurred_at_unix_ms: Utc::now().timestamp_millis(),
                event: Some(wire::core_event::Event::PeerDiscoveryState(
                    wire::PeerDiscoveryState {
                        interface_ipv4: snapshot.interface.to_string(),
                        candidates,
                    },
                )),
            }))
        }
        Command::ControlTask(control) => {
            let task_id = parse_uuid(&control.task_id, "task_id")?;
            let status = match wire::control_task::Operation::try_from(control.operation) {
                Ok(wire::control_task::Operation::Pause) => TaskStatus::Paused,
                Ok(wire::control_task::Operation::Resume) => TaskStatus::Running,
                Ok(wire::control_task::Operation::Cancel) => TaskStatus::Cancelled,
                _ => return Err(CoreError::Protocol("invalid task operation".into())),
            };
            core.control_task(task_id, status).await?;
            Ok(None)
        }
        Command::ApprovalResponse(response) => {
            let resolution = match wire::ApprovalDecision::try_from(response.decision) {
                Ok(wire::ApprovalDecision::ApproveOnce) => ApprovalResolution::Approved {
                    native_authentication_satisfied: response.native_authentication_satisfied,
                },
                Ok(wire::ApprovalDecision::Deny) => ApprovalResolution::Denied,
                _ => return Err(CoreError::Protocol("invalid approval decision".into())),
            };
            core.resolve_approval(
                parse_uuid(&response.approval_id, "approval_id")?,
                parse_uuid(&response.task_id, "task_id")?,
                parse_uuid(&response.action_id, "action_id")?,
                &response.approval_digest,
                resolution,
            )
            .await?;
            Ok(None)
        }
        Command::GetState(request) => Ok(Some(snapshot_event(
            core.snapshot(request.include_completed_tasks).await,
        ))),
        Command::ReadFileActivity(request) => {
            let task = parse_uuid(&request.task_id,"task_id")?;
            let page = core.file_activity_page(task, (!request.cursor.is_empty()).then_some(request.cursor)).await?;
            Ok(Some(wire::CoreEvent {
                event_id: Uuid::new_v4().to_string(), occurred_at_unix_ms: Utc::now().timestamp_millis(),
                event: Some(wire::core_event::Event::FileActivityPage(wire::FileActivityPage {
                    request_id, task_id:task.to_string(), from_unix_ms:page.from.timestamp_millis(), before_unix_ms:page.before.timestamp_millis(),
                    next_cursor:page.next.unwrap_or_default(),
                    entries:page.entries.into_iter().map(|entry| wire::FileActivityEntry {
                        source_task_id:entry.run.to_string(), action_id:entry.action.to_string(), verified_at_unix_ms:entry.when.timestamp_millis(),
                        operation:entry.label.into(), path:entry.path.to_string_lossy().into_owned(),
                        source_path:entry.source.map(|path|path.to_string_lossy().into_owned()).unwrap_or_default(),
                        undone:entry.undone,undo_state:entry.undo,
                    }).collect(),
                })),
            }))
        }
        Command::ReadStoredData(request) => {
            let task = (!request.task_id.is_empty()).then(|| parse_uuid(&request.task_id, "task_id")).transpose()?;
            let inventory = core.stored_data_inventory(task).await?;
            Ok(Some(wire::CoreEvent {
                event_id: Uuid::new_v4().to_string(),
                occurred_at_unix_ms: Utc::now().timestamp_millis(),
                event: Some(wire::core_event::Event::StoredDataInventory(wire::StoredDataInventory {
                    request_id,
                    task_id: task.map(|id| id.to_string()).unwrap_or_default(),
                    chats: inventory.chats,
                    archived_chats: inventory.archived_chats,
                    messages: inventory.messages,
                    preferences: inventory.preferences,
                    saved_memory: inventory.saved_memory,
                    episodic_memory: inventory.episodic_memory,
                    task_runs: inventory.task_runs,
                    skills: inventory.skills,
                    workflows: inventory.workflows,
                    schedules: inventory.schedules,
                    saved_devices: inventory.saved_devices,
                    model_connections: inventory.model_connections,
                })),
            }))
        }
        Command::UpdatePermission(permission) => {
            core.update_permission(&permission.permission, permission.granted)?;
            Ok(None)
        }
        Command::UndoLastAction(undo) => {
            if undo.action_id.is_empty() {
                return Err(CoreError::InvalidAction(
                    "Refresh or update Sage before Undo; the action identity is missing.".into(),
                ));
            }
            core.undo_last_action(
                parse_uuid(&undo.task_id, "task_id")?,
                parse_uuid(&undo.action_id, "action_id")?,
            )
            .await?;
            Ok(None)
        }
        Command::UserAnswer(answer) => {
            core.answer_question(
                parse_uuid(&answer.question_id, "question_id")?,
                parse_uuid(&answer.task_id, "task_id")?,
                parse_uuid(&answer.action_id, "action_id")?,
                answer.answer,
            )
            .await?;
            Ok(None)
        }
        Command::SaveProviderSettings(mut settings) => {
            settings.api_key.zeroize();
            settings.endpoint.zeroize();
            Err(CoreError::PolicyDenied(
                "Provider configuration is disabled; Sage uses only first-party local inference"
                    .into(),
            ))
        }
        Command::TestProviderConnection(mut settings) => {
            settings.api_key.zeroize();
            settings.endpoint.zeroize();
            Ok(Some(provider_connection_result_event(
                request_id,
                false,
                String::new(),
                String::new(),
                "Provider connection tests are disabled in Sage".into(),
            )))
        }
    }
}

async fn handle_model_configuration(
    core: &Arc<SageCore>,
    request_id: String,
    configuration: wire::ModelConfigurationCommand,
) -> CoreResult<wire::CoreEvent> {
    use crate::model_configuration::{ConfigurationView, SaveConnection, Selection};
    use wire::model_configuration_command::Operation;
    let operation = configuration
        .operation
        .ok_or_else(|| CoreError::Protocol("Model configuration operation is missing".into()))?;
    let view: ConfigurationView = match operation {
        Operation::Get(get) => {
            if get.unlock_storage {
                core.unlock_storage().await?;
            }
            core.model_configuration().view()?
        }
        Operation::Save(mut save) => {
            if save.api_key.len() > 4096
                || save.name.len() > 64
                || save.model.len() > 128
                || save.base_url.len() > 2048
            {
                return Err(CoreError::Protocol(
                    "Model connection exceeds its bounds".into(),
                ));
            }
            let input = SaveConnection {
                id: parse_uuid(&save.connection_id, "model connection identity")?,
                expected_revision: save.expected_revision,
                name: std::mem::take(&mut save.name),
                model: std::mem::take(&mut save.model),
                base_url: std::mem::take(&mut save.base_url),
                api_key: zeroize::Zeroizing::new(std::mem::take(&mut save.api_key)),
                select: save.select,
            };
            core.unlock_storage().await?;
            core.model_configuration().save(input).await?
        }
        Operation::Select(select) => {
            let selection = match wire::ModelSelectionKind::try_from(select.selection) {
                Ok(wire::ModelSelectionKind::ModelSelectionDisabled)
                    if select.connection_id.is_empty() =>
                {
                    Selection::Disabled
                }
                Ok(wire::ModelSelectionKind::ModelSelectionStartup)
                    if select.connection_id.is_empty() =>
                {
                    Selection::Startup
                }
                Ok(wire::ModelSelectionKind::ModelSelectionConnection) => Selection::Connection {
                    id: parse_uuid(&select.connection_id, "model connection identity")?,
                },
                Ok(wire::ModelSelectionKind::ModelSelectionNativePackage) if select.connection_id.is_empty() => Selection::NativePackage,
                _ => return Err(CoreError::Protocol("Model selection is invalid".into())),
            };
            core.unlock_storage().await?;
            core.model_configuration()
                .select(selection, select.expected_revision)
                .await?
        }
        Operation::Remove(remove) => {
            let id = parse_uuid(&remove.connection_id, "model connection identity")?;
            core.unlock_storage().await?;
            core.model_configuration()
                .remove(id, remove.expected_revision)
                .await?
        }
        Operation::RetryCleanup(retry) => {
            core.unlock_storage().await?;
            core.model_configuration()
                .retry_cleanup(retry.expected_revision)
                .await?
        }
        Operation::SetCloudInference(preference) => {
            core.unlock_storage().await?;
            core.model_configuration().set_cloud_models_disabled(!preference.enabled, preference.expected_revision)?
        }
        Operation::ImportNativePackage(import) => {
            #[cfg(all(target_os = "macos", feature = "qwen35-worker-generate"))]
            {
                core.unlock_storage().await?;
                core.model_configuration().import_native_package(import.directory.into(), import.expected_revision).await?
            }
            #[cfg(not(all(target_os = "macos", feature = "qwen35-worker-generate")))]
            {
                let _ = import;
                return Err(CoreError::Model("This Sage build cannot load native model packages".into()));
            }
        }
        Operation::ForgetNativePackage(forget) => {
            core.unlock_storage().await?;
            core.model_configuration().forget_native_package(forget.expected_revision).await?
        }
    };
    let (selection, selected_connection_id) = match view.selection {
        Selection::Startup => (
            wire::ModelSelectionKind::ModelSelectionStartup,
            String::new(),
        ),
        Selection::Disabled => (
            wire::ModelSelectionKind::ModelSelectionDisabled,
            String::new(),
        ),
        Selection::NativePackage => (wire::ModelSelectionKind::ModelSelectionNativePackage, String::new()),
        Selection::Connection { id } => (
            wire::ModelSelectionKind::ModelSelectionConnection,
            id.to_string(),
        ),
    };
    Ok(wire::CoreEvent {
        event_id: Uuid::new_v4().to_string(),
        occurred_at_unix_ms: Utc::now().timestamp_millis(),
        event: Some(wire::core_event::Event::ModelConfigurationState(
            wire::ModelConfigurationState {
                request_id,
                storage_locked: view.locked,
                revision: view.revision,
                selection: selection as i32,
                selected_connection_id,
                startup_available: view.startup.id != "unconfigured",
                startup_display_name: view.startup.display_name,
                pending_credential_cleanup: view.pending_cleanup,
                cloud_models_disabled: view.cloud_models_disabled,
                native_import_available: view.native_import_available,
                native_package_saved: view.native_package_saved,
                connections: view
                    .connections
                    .into_iter()
                    .map(|profile| wire::ModelConnectionInfo {
                        connection_id: profile.id.to_string(),
                        name: profile.name,
                        model: profile.model,
                        base_url: profile.base_url,
                        endpoint: profile.endpoint,
                        removal_pending: profile.removing,
                    })
                    .collect(),
            },
        )),
    })
}

fn frame(sequence: u64, payload: wire::frame::Payload) -> wire::Frame {
    wire::Frame {
        protocol_version: PROTOCOL_VERSION,
        sequence,
        payload: Some(payload),
    }
}

fn snapshot_event(snapshot: crate::events::StateSnapshot) -> wire::CoreEvent {
    wire::CoreEvent {
        event_id: Uuid::new_v4().to_string(),
        occurred_at_unix_ms: Utc::now().timestamp_millis(),
        event: Some(wire::core_event::Event::StateSnapshot(
            wire::StateSnapshot {
                browser_tab_opening_connected: snapshot.browser_tab_opening_connected,
                tasks: snapshot.tasks.into_iter().map(task_to_wire).collect(),
                pending_approvals: snapshot
                    .pending_approvals
                    .into_iter()
                    .map(|p| wire::ApprovalRequest {
                        approval_id: p.approval_id.to_string(),
                        approval_digest: p.digest,
                        task_id: p.task_id.to_string(),
                        action_id: p.action_id.to_string(),
                        title: "Review prepared action".into(),
                        explanation: p.explanation,
                        resource: p.resource,
                        risk: risk_to_wire(p.risk) as i32,
                        expires_at_unix_ms: p.expires_at.timestamp_millis(),
                        reversible: p.reversible,
                        requires_native_authentication: p.requires_native_authentication,
                    })
                    .collect(),
                pending_questions: snapshot
                    .pending_questions
                    .into_iter()
                    .map(|q| wire::QuestionRequest {
                        question_id: q.question_id.to_string(),
                        task_id: q.task_id.to_string(),
                        action_id: q.action_id.to_string(),
                        question: q.question,
                        expires_at_unix_ms: q.expires_at.timestamp_millis(),
                    })
                    .collect(),
                storage_locked: snapshot.storage_locked,
                core_version: snapshot.core_version,
                protocol_version: snapshot.protocol_version,
                knowledge: snapshot
                    .knowledge
                    .and_then(|knowledge| serde_json::to_string(&knowledge).ok())
                    .map(|json| wire::KnowledgeState { json, ..Default::default() }),
                provider_settings: Vec::new(),
            },
        )),
    }
}

fn provider_connection_result_event(
    request_id: String,
    success: bool,
    provider: String,
    model: String,
    message: String,
) -> wire::CoreEvent {
    wire::CoreEvent {
        event_id: Uuid::new_v4().to_string(),
        occurred_at_unix_ms: Utc::now().timestamp_millis(),
        event: Some(wire::core_event::Event::ProviderConnectionResult(
            wire::ProviderConnectionResult {
                request_id,
                success,
                provider,
                model,
                message,
            },
        )),
    }
}

fn event_to_wire(event: CoreEvent) -> wire::CoreEvent {
    let event_id = event.id.to_string();
    let occurred_at_unix_ms = event.occurred_at.timestamp_millis();
    let task_id = event.task_id.map(|id| id.to_string()).unwrap_or_default();
    let payload = match event.kind {
        CoreEventKind::DecisionResolved { decision_id, state } => {
            wire::core_event::Event::DecisionResolved(wire::DecisionResolved {
                decision_id: decision_id.to_string(),
                task_id,
                state,
            })
        }
        CoreEventKind::ModelResponse { text, finished } => {
            wire::core_event::Event::ModelResponseDelta(wire::ModelResponseDelta {
                task_id,
                text,
                finished,
            })
        }
        CoreEventKind::ApprovalRequested {
            approval_id,
            action_id,
            digest,
            explanation,
            resource,
            risk,
            expires_at,
            reversible,
            requires_native_authentication,
        } => wire::core_event::Event::ApprovalRequest(wire::ApprovalRequest {
            approval_id: approval_id.to_string(),
            approval_digest: digest,
            task_id,
            action_id: action_id.to_string(),
            title: "SAGE needs approval".into(),
            explanation,
            resource,
            risk: risk_to_wire(risk) as i32,
            expires_at_unix_ms: expires_at.timestamp_millis(),
            reversible,
            requires_native_authentication,
        }),
        CoreEventKind::QuestionRequested {
            question_id,
            action_id,
            question,
            expires_at,
        } => wire::core_event::Event::QuestionRequest(wire::QuestionRequest {
            question_id: question_id.to_string(),
            task_id,
            action_id: action_id.to_string(),
            question,
            expires_at_unix_ms: expires_at.timestamp_millis(),
        }),
        CoreEventKind::Error {
            code,
            message,
            recoverable,
        } => wire::core_event::Event::Error(wire::ErrorEvent {
            request_id: String::new(),
            task_id,
            code,
            message,
            recoverable,
        }),
        CoreEventKind::TaskCompleted { outcome } => {
            wire::core_event::Event::Notification(wire::NotificationEvent {
                title: "Task completed".into(),
                body: outcome,
                task_id,
            })
        }
        kind => wire::core_event::Event::AgentEvent(agent_event(task_id, kind)),
    };
    wire::CoreEvent {
        event_id,
        occurred_at_unix_ms,
        event: Some(payload),
    }
}

fn agent_event(task_id: String, kind: CoreEventKind) -> wire::AgentEvent {
    let (action_id, name, title, detail, risk) = match kind {
        CoreEventKind::ModelResponse { text, .. } => (
            String::new(),
            "model_response",
            "Response".into(),
            text,
            None,
        ),
        CoreEventKind::TaskStarted => (
            String::new(),
            "task_started",
            "Task started".into(),
            String::new(),
            None,
        ),
        CoreEventKind::PlanGenerated { action_count } => (
            String::new(),
            "plan_generated",
            "Plan ready".into(),
            format!("{action_count} structured actions"),
            None,
        ),
        CoreEventKind::ActionProposed { action_id, summary } => (
            action_id.to_string(),
            "action_proposed",
            "Action proposed".into(),
            summary,
            None,
        ),
        CoreEventKind::PolicyDenied { action_id, reason } => (
            action_id.to_string(),
            "policy_denied",
            "Policy denied action".into(),
            reason,
            Some(RiskLevel::Prohibited),
        ),
        CoreEventKind::ApprovalResolved {
            action_id,
            approved,
        } => (
            action_id.to_string(),
            "approval_resolved",
            "Approval resolved".into(),
            format!("approved={approved}"),
            None,
        ),
        CoreEventKind::ActionStarted {
            action_id,
            implementation,
        } => (
            action_id.to_string(),
            "action_started",
            "Action started".into(),
            implementation,
            None,
        ),
        CoreEventKind::ActionSucceeded { action_id, summary } => (
            action_id.to_string(),
            "action_succeeded",
            "Action verified".into(),
            summary,
            None,
        ),
        CoreEventKind::ActionFailed { action_id, error } => (
            action_id.to_string(),
            "action_failed",
            "Action failed".into(),
            error,
            None,
        ),
        CoreEventKind::ObservationReceived { action_id, summary } => (
            action_id.to_string(),
            "observation_received",
            "State observed".into(),
            summary,
            None,
        ),
        CoreEventKind::VerificationFailed { action_id, reason } => (
            action_id.to_string(),
            "verification_failed",
            "Verification failed".into(),
            reason,
            None,
        ),
        CoreEventKind::ReplanningStarted { attempt } => (
            String::new(),
            "replanning_started",
            "Replanning".into(),
            format!("attempt {attempt}"),
            None,
        ),
        CoreEventKind::ReferenceContext { summary } => (
            String::new(),
            "reference_context",
            "Current context".into(),
            summary,
            None,
        ),
        CoreEventKind::EditorGuidance { action_id, text, .. } => (
            action_id.to_string(),
            "editor_guidance",
            "Editor suggestions".into(),
            text,
            None,
        ),
        CoreEventKind::PermissionChanged {
            permission,
            granted,
        } => (
            String::new(),
            "permission_changed",
            "Permission changed".into(),
            format!("{permission}: {granted}"),
            None,
        ),
        CoreEventKind::ModelDisconnected { provider } => (
            String::new(),
            "model_disconnected",
            "Model disconnected".into(),
            provider,
            None,
        ),
        CoreEventKind::SandboxTerminated { reason } => (
            String::new(),
            "sandbox_terminated",
            "Sandbox terminated".into(),
            reason,
            None,
        ),
        CoreEventKind::TaskStatusChanged { status, summary } => (
            String::new(),
            "task_status_changed",
            format!("Task {status:?}"),
            summary,
            None,
        ),
        CoreEventKind::UndoChanged { action_id, phase } => (
            action_id.to_string(),
            "undo_changed",
            if phase == crate::domain::UndoPhase::Verified {
                "Undo verified"
            } else {
                "Undo"
            }
            .into(),
            phase.summary().into(),
            None,
        ),
        CoreEventKind::ApprovalRequested { .. }
        | CoreEventKind::DecisionResolved { .. }
        | CoreEventKind::QuestionRequested { .. }
        | CoreEventKind::TaskCompleted { .. }
        | CoreEventKind::Error { .. } => (
            String::new(),
            "event",
            "SAGE event".into(),
            String::new(),
            None,
        ),
    };
    wire::AgentEvent {
        task_id,
        action_id,
        kind: name.into(),
        title,
        detail,
        risk: risk.map_or(wire::RiskLevel::Unspecified as i32, |value| {
            risk_to_wire(value) as i32
        }),
    }
}

fn task_to_wire(task: Task) -> wire::TaskUpdate {
    let facts = crate::domain::ExecutionFacts::for_task(&task);
    let completed_actions = facts.verified;
    let total_actions = task.current_actions().count() as u32;
    let (intent_revision, intent_change_summary) = task
        .intent
        .as_ref()
        .map(|intent| (intent.revision, intent.change_summary.clone()))
        .unwrap_or_default();
    let current_action = task
        .current_actions()
        .map(|(_, action)| action)
        .find(|action| {
            matches!(
                action.status,
                crate::domain::ActionStatus::Running
                    | crate::domain::ActionStatus::WaitingForApproval
                    | crate::domain::ActionStatus::Verifying
            )
        })
        .map(|action| crate::intent::summary(&action.proposal.action))
        .unwrap_or_default();
    wire::TaskUpdate {
        file_activity_report: crate::file_activity::has_report(&task),
        stored_data_report: crate::stored_data::has_report(&task),
        sage_settings_confirmation: task.status == TaskStatus::Succeeded
            && crate::sage_preferences::verified_summary(&task).as_ref() == task.final_outcome.as_ref()
            && task.final_outcome.is_some(),
        suggested_work_setup: task.setup_suggestion.as_ref()
            .filter(|_| task.status == TaskStatus::Answered)
            .cloned().unwrap_or_default(),
        read_only_task: total_actions > 0 && task.current_actions().all(|(_, state)|
            crate::features::is_read_only_data(&state.proposal.action)
                || matches!(state.proposal.action, crate::domain::Action::ResearchPublic { .. })),
        read_scope_roots: task
            .contract
            .as_ref()
            .map(|contract| {
                contract
                    .resources
                    .iter()
                    .filter(|scope| scope.effects.contains(&crate::contracts::Effect::Read))
                    .map(|scope| scope.root.to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default(),
        intent_revision,
        intent_change_summary,
        routine_summary: if task.compiled_routine.is_some() {
            "Using your reviewed routine".into()
        } else {
            String::new()
        },
        task_id: task.id.to_string(),
        control_scope_id: task.control_scope().to_string(),
        continued_task_id: task
            .continued_by
            .map(|id| id.to_string())
            .unwrap_or_default(),
        request: task.request,
        status: task_status_to_wire(task.status) as i32,
        summary: task.goal.unwrap_or_default(),
        completed_actions,
        total_actions,
        current_action,
        final_outcome: task.final_outcome.unwrap_or_default(),
        undo_available: task.rollback_available,
        undo_action_id: task
            .rollback_action_id
            .map(|id| id.to_string())
            .unwrap_or_default(),
        undo_state: task
            .undo
            .as_ref()
            .map(|undo| undo.phase.as_str())
            .unwrap_or_default()
            .into(),
        undo_summary: task
            .undo
            .as_ref()
            .map(|undo| undo.phase.summary())
            .unwrap_or_default()
            .into(),
        execution_facts: Some(wire::ExecutionFacts {
            verified: facts.verified,
            failed: facts.failed,
            pending: facts.pending,
            uncertain: facts.uncertain,
            undone: facts.undone,
            summary: facts.summary(),
        }),
        conversation_id: task
            .conversation_id
            .map(|id| id.to_string())
            .unwrap_or_default(),
        message_id: task.message_id.map(|id| id.to_string()).unwrap_or_default(),
        actions: task
            .actions
            .values()
            .map(|state| wire::ActionProgress {
                action_id: state.proposal.id.to_string(),
                summary: crate::intent::summary(&state.proposal.action),
                status: if task
                    .intent
                    .as_ref()
                    .is_some_and(|intent| intent.retired.contains(&state.proposal.id))
                {
                    "replaced".into()
                } else if task.undone_actions.contains(&state.proposal.id) {
                    "undone".into()
                } else if task.undo.as_ref().is_some_and(|undo| {
                    undo.action_id == state.proposal.id
                        && matches!(
                            undo.phase,
                            crate::domain::UndoPhase::Dispatched
                                | crate::domain::UndoPhase::Uncertain
                        )
                }) {
                    "undo_uncertain".into()
                } else {
                    format!("{:?}", state.status).to_ascii_lowercase()
                },
            })
            .collect(),
    }
}

fn task_status_to_wire(status: TaskStatus) -> wire::TaskStatus {
    match status {
        TaskStatus::Pending => wire::TaskStatus::Pending,
        TaskStatus::Planning => wire::TaskStatus::Planning,
        TaskStatus::Running => wire::TaskStatus::Running,
        TaskStatus::WaitingForApproval => wire::TaskStatus::WaitingForApproval,
        TaskStatus::WaitingForUser => wire::TaskStatus::WaitingForUser,
        TaskStatus::Paused => wire::TaskStatus::Paused,
        TaskStatus::Succeeded => wire::TaskStatus::Succeeded,
        TaskStatus::Answered => wire::TaskStatus::Answered,
        TaskStatus::Partial => wire::TaskStatus::Partial,
        TaskStatus::Failed => wire::TaskStatus::Failed,
        TaskStatus::Cancelled => wire::TaskStatus::Cancelled,
        TaskStatus::Interrupted => wire::TaskStatus::Interrupted,
    }
}

fn risk_to_wire(risk: RiskLevel) -> wire::RiskLevel {
    match risk {
        RiskLevel::Safe => wire::RiskLevel::Safe,
        RiskLevel::Sensitive => wire::RiskLevel::Sensitive,
        RiskLevel::Consequential => wire::RiskLevel::Consequential,
        RiskLevel::Destructive => wire::RiskLevel::Destructive,
        RiskLevel::Privileged => wire::RiskLevel::Privileged,
        RiskLevel::Prohibited => wire::RiskLevel::Prohibited,
    }
}

pub(super) fn error_event(request_id: String, error: CoreError) -> wire::CoreEvent {
    // A transient failure can occur before a retry reaches the durable inbox.
    // The client must retain that retry's identity: an earlier attempt may have
    // committed even though this session could not confirm it.
    let retryable = matches!(
        error,
        CoreError::Busy(_)
            | CoreError::Storage(_)
            | CoreError::SecretStore(_)
            | CoreError::Io(_)
            | CoreError::Timeout(_)
            | CoreError::ExecutorUnavailable(_)
    );
    wire::CoreEvent {
        event_id: Uuid::new_v4().to_string(),
        occurred_at_unix_ms: Utc::now().timestamp_millis(),
        event: Some(wire::core_event::Event::Error(wire::ErrorEvent {
            request_id,
            task_id: String::new(),
            code: if retryable {
                "ipc_command_retryable"
            } else {
                "ipc_command_failed"
            }
            .into(),
            message: error.to_string(),
            recoverable: true,
        })),
    }
}

fn parse_uuid(value: &str, field: &str) -> CoreResult<Uuid> {
    Uuid::parse_str(value).map_err(|_| CoreError::Protocol(format!("{field} is not a valid UUID")))
}

#[cfg(all(test, target_os = "macos"))]
#[path = "generation_queue_flow_tests.rs"]
mod generation_queue_flow_tests;

#[cfg(test)]
pub(super) mod protocol_v2_tests {
    use super::*;
    use crate::{model::UnconfiguredModelProvider, secrets::SecretBytes};

    #[cfg(target_os = "macos")]
    pub(crate) async fn file_activity_command(
        core: &Arc<SageCore>,
        task: Uuid,
        cursor: &str,
        negotiate: bool,
    ) -> wire::core_event::Event {
        native_report_command(core, wire::ui_command::Command::ReadFileActivity(wire::ReadFileActivity {
            task_id: task.to_string(), cursor: cursor.into(),
        }), crate::file_activity::FEATURE, negotiate).await
    }

    #[cfg(target_os = "macos")]
    pub(crate) async fn native_report_command(
        core: &Arc<SageCore>,
        operation: wire::ui_command::Command,
        feature: &str,
        negotiate: bool,
    ) -> wire::core_event::Event {
        let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32])));
        let (mut client, server) = tokio::io::duplex(8_192);
        let session = tokio::spawn(handle_connection(server, core.clone(), auth));
        let feature = feature.to_owned();
        let features = if negotiate { vec![feature.clone()] } else { vec![] };
        let result = handshake_with_features(&mut client, wire::ClientKind::Macos, &[7; 32], &features).await;
        assert_eq!(result.negotiated_features, features);
        for kind in [wire::ClientKind::Browser, wire::ClientKind::Diagnostic] {
            assert!(negotiate_features(kind as i32, std::slice::from_ref(&feature)).is_empty());
        }
        let request_id = Uuid::new_v4().to_string();
        let command = wire::UiCommand {
            request_id: request_id.clone(),
            command: Some(operation),
        };
        write_frame(&mut client, &frame(2, wire::frame::Payload::UiCommand(command))).await.unwrap();
        let reply = timeout(Duration::from_secs(3), async {
            loop {
                let Some(wire::frame::Payload::CoreEvent(event)) = read_frame(&mut client).await.unwrap().payload else {
                    continue;
                };
                let Some(payload) = event.event else { continue };
                match &payload {
                    wire::core_event::Event::FileActivityPage(page) if page.request_id == request_id => break payload,
                    wire::core_event::Event::StoredDataInventory(inventory) if inventory.request_id == request_id => break payload,
                    wire::core_event::Event::Error(error) if error.request_id == request_id => break payload,
                    _ => {}
                }
            }
        }).await.unwrap();
        drop(client);
        assert!(timeout(Duration::from_secs(2), session).await.unwrap().unwrap().is_err());
        reply
    }

    #[test]
    fn scanned_pdf_navigation_requires_native_base_negotiation() {
        use crate::pdf_navigation::{FEATURE, SCAN_FEATURE};

        let both = vec![FEATURE.into(), SCAN_FEATURE.into()];
        assert!(negotiate_features(wire::ClientKind::Browser as i32, &both).is_empty());
        assert!(
            negotiate_features(wire::ClientKind::Macos as i32, &[SCAN_FEATURE.into()]).is_empty()
        );
        let expected = if cfg!(target_os = "macos") {
            both.clone()
        } else {
            vec![]
        };
        assert_eq!(
            negotiate_features(wire::ClientKind::Macos as i32, &both),
            expected
        );
    }

    #[test]
    fn conversation_navigation_is_negotiated_only_with_the_native_client() {
        let feature = vec![crate::conversation_navigation::FEATURE.into()];
        for kind in [wire::ClientKind::Browser, wire::ClientKind::Diagnostic] {
            assert!(negotiate_features(kind as i32, &feature).is_empty());
        }
        assert_eq!(negotiate_features(wire::ClientKind::Macos as i32, &feature),
            if cfg!(target_os="macos") { feature } else { vec![] });
        assert!(negotiate_features(wire::ClientKind::Macos as i32, &[]).is_empty());
    }

    #[test]
    fn current_share_reference_is_negotiated_only_with_the_native_client() {
        let feature = vec![crate::share_reference::FEATURE.into()];
        for kind in [wire::ClientKind::Browser, wire::ClientKind::Diagnostic] {
            assert!(negotiate_features(kind as i32, &feature).is_empty());
        }
        let expected = if cfg!(target_os = "macos") { feature } else { vec![] };
        assert_eq!(
            negotiate_features(wire::ClientKind::Macos as i32, &expected),
            expected
        );
    }

    #[tokio::test]
    async fn empty_conversation_history_replies_keep_request_and_conversation_identity() {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(crate::config::CoreConfig::for_test(data.path()), Arc::new(UnconfiguredModelProvider)).unwrap();
        let conversation_id = Uuid::new_v4().to_string();
        for _ in 0..2 {
            let request_id = Uuid::new_v4().to_string();
            let event = handle_command(&core, wire::UiCommand {
                request_id: request_id.clone(), command: Some(wire::ui_command::Command::KnowledgeCommand(wire::KnowledgeCommand {
                    operation: "list".into(), conversation_id: conversation_id.clone(), ..Default::default()
                })),
            }).await.unwrap().unwrap();
            let Some(wire::core_event::Event::KnowledgeState(state)) = event.event else { panic!("history reply expected") };
            assert_eq!(state.request_id, request_id);
            assert_eq!(state.conversation_id, conversation_id);
            let value: serde_json::Value = serde_json::from_str(&state.json).unwrap();
            assert_eq!(value["messages"], serde_json::json!([]));
        }
    }

    #[test]
    fn read_only_presentation_is_derived_from_the_graph_not_model_answer_text() {
        use crate::model::{ModelTurn, parse_turn};
        use serde_json::json;
        for (actions, read_only) in [
            (json!([{"kind":"inspect_model_connections","payload":{},"depends_on":[]}]),true),
            (json!([{"kind":"read_file","payload":{"path":"/tmp/fixture.txt","max_bytes":128},"depends_on":[]}]),true),
            (json!([{"kind":"organize_folder","payload":{"organization":{"root":"/tmp/fixture","rules":[],"preview":true}},"depends_on":[]}]),true),
            (json!([{"kind":"organize_folder","payload":{"organization":{"root":"/tmp/fixture","rules":[],"preview":false}},"depends_on":[]}]),false),
            (json!([{"kind":"read_file","payload":{"path":"/tmp/fixture.txt","max_bytes":128},"depends_on":[]},{"kind":"write_file","payload":{"path":"/tmp/result.txt","content":"fixture","overwrite":false},"depends_on":[0]}]),false),
        ] {
            let mut task = Task::new("Inspect the requested data");
            let ModelTurn::Actions(graph) = parse_turn(&json!({"goal":"Inspect requested data","answer":"","actions":actions}).to_string(),task.id).unwrap() else { panic!("fixture action graph") };
            task.install_plan(graph).unwrap();
            task.final_outcome = Some("A model claims this is an observation".into());
            assert_eq!(task_to_wire(task).read_only_task,read_only);
        }
        assert!(!task_to_wire(Task::new("No action graph")).read_only_task);
    }

    #[test]
    fn manual_retry_receives_original_read_folders_without_other_authority() {
        use crate::contracts::{Effect, ResourceScope, RunContract};
        use prost::Message;
        use std::collections::BTreeSet;

        let mut task = Task::new("Read sample.txt");
        let mut contract = RunContract::local(task.id);
        contract.resources = vec![
            ResourceScope {
                root: "/tmp/read-folder".into(),
                effects: BTreeSet::from([Effect::Read]),
            },
            ResourceScope {
                root: "/tmp/create-folder".into(),
                effects: BTreeSet::from([Effect::Create]),
            },
            ResourceScope {
                root: "/tmp/read-create-folder".into(),
                effects: BTreeSet::from([Effect::Read, Effect::Create]),
            },
        ];
        contract
            .data_destinations
            .insert("https://provider.example".into());
        task.contract = Some(contract);
        let update = task_to_wire(task);
        let decoded = wire::TaskUpdate::decode(update.encode_to_vec().as_slice()).unwrap();
        assert_eq!(
            decoded.read_scope_roots,
            ["/tmp/read-folder", "/tmp/read-create-folder"]
        );
        assert!(decoded.actions.is_empty());
    }

    #[test]
    fn browser_search_preview_explains_missing_companion_without_claiming_dispatch() {
        let intent = crate::intent::preparation("Open Chrome and search YouTube", &[]).unwrap();
        assert_eq!(
            unavailable_intent_detail(&intent, false),
            "Chrome will open first. Its Sage companion must connect before the URL can be sent."
        );
        assert_eq!(
            unavailable_intent_detail(&intent, true),
            "A required action is unavailable on this device or its native connection is offline."
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn missing_literal_app_clears_typed_and_streamed_preview_without_dispatch() {
        let (_data, core) = crate::preparation::tests::core();
        let (mut requests, _cancelled) = crate::preparation::tests::native(&core, "routing-preview").await;
        for (voice_input, text) in [
            (false, "Open the archived planning discussion."),
            (true, "Open the archived planning discussion and then"),
        ] {
            let input = wire::UpdateIntent {
                stream_id: Uuid::new_v4().to_string(), revision: 1, text: text.into(), voice_input,
                ..Default::default()
            };
            let initial = handle_command(&core, wire::UiCommand {
                request_id: Uuid::new_v4().to_string(),
                command: Some(wire::ui_command::Command::UpdateIntent(input.clone())),
            }).await.unwrap().unwrap();
            let running = core.clone();
            let pending = tokio::spawn(async move { prepare_preview(&running, &input, initial).await });
            let request = timeout(Duration::from_secs(2), requests.recv()).await.unwrap().unwrap();
            assert_eq!(request.operation, "application_identity");
            assert!(request.grant.is_none());
            core.adapters.complete("routing-preview", wire::AdapterResult {
                request_id: request.request_id, success: true,
                json: serde_json::json!({"resolution":"not_found"}).to_string(), ..Default::default()
            }).await.unwrap();
            let event = pending.await.unwrap().unwrap();
            let Some(wire::core_event::Event::IntentPreview(preview)) = event.event else { panic!("expected preview") };
            assert!(!preview.compiled_locally);
            assert!(preview.steps.is_empty());
            assert!(preview.streamed_prefix.is_empty());
            assert_ne!(preview.status, "unavailable");
            assert!(core.snapshot(true).await.tasks.is_empty());
            assert!(requests.try_recv().is_err());
        }
    }

    async fn browser_preview_for_accessibility(accessibility_allowed: bool) -> wire::IntentPreview {
        use crate::{application_target::ApplicationTarget, execution::bridge::AdapterEndpoint};
        use tokio::sync::mpsc;

        let (_data, core) = crate::preparation::tests::core();
        let session = Uuid::new_v4().to_string();
        let (requests, mut receiver) = mpsc::channel(8);
        let (cancellations, _cancelled) = mpsc::channel(8);
        core.adapters
            .register(
                "native",
                &session,
                wire::ClientKind::Macos as i32,
                AdapterEndpoint {
                    requests,
                    cancellations: Some(cancellations),
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[NATIVE_READINESS_FEATURE.into()],
            )
            .await
            .unwrap();
        let browser_session = Uuid::new_v4().to_string();
        let (browser_requests, _browser_receiver) = mpsc::channel(8);
        core.adapters
            .register(
                "browser",
                &browser_session,
                wire::ClientKind::Browser as i32,
                AdapterEndpoint {
                    requests: browser_requests,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[BROWSER_TAB_OPENING_FEATURE.into()],
            )
            .await
            .unwrap();

        let input = wire::UpdateIntent {
            stream_id: Uuid::new_v4().to_string(),
            revision: 1,
            text: "Open Chrome and search YouTube".into(),
            ..Default::default()
        };
        let event = wire::CoreEvent {
            event_id: Uuid::new_v4().to_string(),
            occurred_at_unix_ms: Utc::now().timestamp_millis(),
            event: Some(wire::core_event::Event::IntentPreview(
                wire::IntentPreview {
                    status: "preparing".into(),
                    compiled_locally: true,
                    steps: vec!["Open Chrome and search YouTube".into()],
                    ..Default::default()
                },
            )),
        };
        let preview_core = core.clone();
        let preview_input = input.clone();
        let pending =
            tokio::spawn(
                async move { prepare_preview(&preview_core, &preview_input, event).await },
            );

        let identity = timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .expect("application identity request");
        assert_eq!(identity.operation, "application_identity");
        let code_digests = vec!["ab".repeat(20)];
        let target = ApplicationTarget {
            platform: "macos".into(),
            bundle_path: "/Applications/Google Chrome.app".into(),
            identifier: "com.google.Chrome".into(),
            code_digest: ApplicationTarget::code_set_digest(&code_digests),
            code_digests,
            signer: "Google LLC".into(),
        };
        core.adapters
            .complete(
                &session,
                wire::AdapterResult {
                    request_id: identity.request_id,
                    success: true,
                    json: "{}".into(),
                    application_target: Some(target.to_wire()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let readiness = timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .expect("native readiness request");
        assert_eq!(readiness.operation, "readiness");
        core.adapters
            .complete(
                &session,
                wire::AdapterResult {
                    request_id: readiness.request_id,
                    success: true,
                    json: serde_json::json!({
                        "accessibility_allowed": accessibility_allowed
                    })
                    .to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let event = pending.await.unwrap().expect("prepared preview event");
        let Some(wire::core_event::Event::IntentPreview(preview)) = event.event else {
            panic!("expected browser intent preview")
        };
        preview
    }

    #[tokio::test]
    async fn browser_preview_uses_companion_without_accessibility_readiness() {
        let without_accessibility = browser_preview_for_accessibility(false).await;
        assert_eq!(without_accessibility.status, "prepared");
        assert!(without_accessibility.detail.contains("Send when ready"));

        let with_accessibility = browser_preview_for_accessibility(true).await;
        assert_eq!(with_accessibility.status, "prepared");
        assert!(with_accessibility.detail.contains("Send when ready"));
    }

    #[tokio::test]
    async fn package_build_identity_survives_the_full_authenticated_handshake() {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let (mut client, server) = tokio::io::duplex(16 * 1024);
        let session = tokio::spawn(handle_connection(
            server,
            core,
            Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32]))),
        ));
        let build = runtime_build_feature();
        let result = timeout(
            Duration::from_secs(2),
            handshake_with_features(
                &mut client,
                wire::ClientKind::Macos,
                &[7; 32],
                std::slice::from_ref(&build),
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            result.negotiated_features.contains(&build),
            cfg!(target_os = "macos")
        );
        drop(client);
        session.abort();
    }

    #[test]
    fn learned_control_feature_requires_explicit_mac_client_support() {
        let features = vec![
            APPLICATION_CONTROL_FEATURE.to_owned(),
            WORLD_MODEL_FEATURE.to_owned(),
        ];
        assert_eq!(
            negotiate_features(wire::ClientKind::Diagnostic as i32, &features),
            vec![WORLD_MODEL_FEATURE.to_owned()]
        );
        assert_eq!(
            negotiate_features(
                wire::ClientKind::Macos as i32,
                &[WORLD_MODEL_FEATURE.into()]
            ),
            vec![WORLD_MODEL_FEATURE.to_owned()]
        );
        assert_eq!(
            negotiate_features(wire::ClientKind::Macos as i32, &features),
            if cfg!(target_os = "macos") {
                vec![
                    APPLICATION_CONTROL_FEATURE.to_owned(),
                    WORLD_MODEL_FEATURE.to_owned(),
                ]
            } else {
                vec![WORLD_MODEL_FEATURE.to_owned()]
            }
        );
        let procedure_features = vec![
            APPLICATION_CONTROL_FEATURE.to_owned(),
            PROCEDURE_EXECUTION_FEATURE.to_owned(),
            WORLD_MODEL_FEATURE.to_owned(),
        ];
        assert_eq!(
            negotiate_features(wire::ClientKind::Macos as i32, &procedure_features),
            if cfg!(target_os = "macos") {
                vec![
                    APPLICATION_CONTROL_FEATURE.to_owned(),
                    PROCEDURE_EXECUTION_FEATURE.to_owned(),
                    WORLD_MODEL_FEATURE.to_owned(),
                ]
            } else {
                vec![WORLD_MODEL_FEATURE.to_owned()]
            }
        );
        assert_eq!(
            negotiate_features(
                wire::ClientKind::Macos as i32,
                &[
                    APPLICATION_CONTROL_FEATURE.into(),
                    PROCEDURE_EXECUTION_FEATURE.into()
                ],
            ),
            if cfg!(target_os = "macos") {
                vec![APPLICATION_CONTROL_FEATURE.to_owned()]
            } else {
                Vec::new()
            }
        );
        assert!(requires_procedure_execution_feature("run_stream_procedure"));
        assert!(requires_procedure_execution_feature("run_file_stream_copy"));
        assert!(requires_procedure_execution_feature("run_goal"));
        assert!(!requires_procedure_execution_feature("synthesize_goal"));
        assert!(requires_native_file_stream_feature("run_stream_procedure"));
        assert!(requires_native_file_stream_feature("run_file_stream_copy"));
        assert!(!requires_native_file_stream_feature("run_goal"));
        assert!(requires_lan_device_discovery_feature(
            "discover_upnp_media_renderers"
        ));
        assert!(!requires_lan_device_discovery_feature(
            "discover_current_application"
        ));
        assert!(requires_lan_renderer_observation_feature(
            "observe_upnp_transport"
        ));
        assert!(requires_lan_renderer_observation_feature(
            "observe_upnp_protocol_info"
        ));
        assert!(!requires_lan_renderer_observation_feature(
            "discover_upnp_media_renderers"
        ));
        let lan_observation_features = vec![
            LAN_DEVICE_DISCOVERY_FEATURE.to_owned(),
            LAN_RENDERER_OBSERVATION_FEATURE.to_owned(),
        ];
        assert!(negotiated_lan_renderer_observation(
            &lan_observation_features
        ));
        assert!(!negotiated_lan_renderer_observation(&[
            LAN_DEVICE_DISCOVERY_FEATURE.to_owned()
        ]));
        assert!(!negotiated_lan_renderer_observation(&[
            LAN_RENDERER_OBSERVATION_FEATURE.to_owned()
        ]));
        assert_eq!(
            negotiate_features(
                wire::ClientKind::Diagnostic as i32,
                &lan_observation_features
            ),
            vec![LAN_DEVICE_DISCOVERY_FEATURE.to_owned()]
        );
        assert_eq!(
            negotiate_features(wire::ClientKind::Macos as i32, &lan_observation_features),
            if cfg!(target_os = "macos") {
                vec![
                    LAN_DEVICE_DISCOVERY_FEATURE.to_owned(),
                    LAN_RENDERER_OBSERVATION_FEATURE.to_owned(),
                ]
            } else {
                vec![LAN_DEVICE_DISCOVERY_FEATURE.to_owned()]
            }
        );
        let file_stream_features = vec![
            APPLICATION_CONTROL_FEATURE.to_owned(),
            PROCEDURE_EXECUTION_FEATURE.to_owned(),
            WORLD_MODEL_FEATURE.to_owned(),
            NATIVE_FILE_STREAM_FEATURE.to_owned(),
        ];
        assert_eq!(
            negotiate_features(wire::ClientKind::Macos as i32, &file_stream_features),
            if cfg!(target_os = "macos") {
                vec![
                    APPLICATION_CONTROL_FEATURE.to_owned(),
                    NATIVE_FILE_STREAM_FEATURE.to_owned(),
                    PROCEDURE_EXECUTION_FEATURE.to_owned(),
                    WORLD_MODEL_FEATURE.to_owned(),
                ]
            } else {
                vec![WORLD_MODEL_FEATURE.to_owned()]
            }
        );
        let peer_discovery_features = vec![SAGE_PEER_DISCOVERY_FEATURE.to_owned()];
        let device_features=vec![DEVICE_DIRECTORY_FEATURE.to_owned()];
        for kind in [wire::ClientKind::Diagnostic,wire::ClientKind::Browser] {
            assert!(negotiate_features(kind as i32,&device_features).is_empty());
        }
        assert_eq!(negotiate_features(wire::ClientKind::Macos as i32,&device_features),
            if cfg!(target_os="macos") {device_features} else {vec![]});
        assert_eq!(
            negotiate_features(
                wire::ClientKind::Diagnostic as i32,
                &peer_discovery_features
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            negotiate_features(wire::ClientKind::Macos as i32, &peer_discovery_features),
            if cfg!(target_os = "macos") {
                peer_discovery_features
            } else {
                Vec::new()
            }
        );
        let peer_pairing_features = vec![
            SAGE_PEER_DISCOVERY_FEATURE.to_owned(),
            SAGE_PEER_PAIRING_FEATURE.to_owned(),
        ];
        assert_eq!(
            negotiate_features(wire::ClientKind::Diagnostic as i32, &peer_pairing_features),
            Vec::<String>::new()
        );
        assert_eq!(
            negotiate_features(wire::ClientKind::Macos as i32, &peer_pairing_features),
            if cfg!(target_os = "macos") {
                peer_pairing_features.clone()
            } else {
                Vec::new()
            }
        );
        let peer_command = wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::PeerCommand(wire::PeerCommand {
                command: Some(wire::peer_command::Command::Discover(
                    wire::PeerDiscoveryRequest {
                        interface_ipv4: String::new(),
                        scan_duration_ms: 2_500,
                    },
                )),
            })),
        };
        assert!(requires_sage_peer_discovery_feature(&peer_command));
        let pairing_command = wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::PeerCommand(wire::PeerCommand {
                command: Some(wire::peer_command::Command::CreateInvitation(
                    wire::PeerPairingInvitationRequest::default(),
                )),
            })),
        };
        assert!(requires_sage_peer_discovery_feature(&pairing_command));
        assert!(requires_sage_peer_pairing_feature(&pairing_command));
        assert!(!requires_sage_peer_discovery_feature(&wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::GetState(
                wire::GetState::default()
            )),
        }));
    }

    #[test]
    fn native_text_entry_feature_is_negotiated_only_for_mac_clients() {
        let feature = vec![APPLICATION_TEXT_ENTRY_FEATURE.to_owned()];
        assert_eq!(
            negotiate_features(wire::ClientKind::Diagnostic as i32, &feature),
            Vec::<String>::new()
        );
        assert_eq!(
            negotiate_features(wire::ClientKind::Macos as i32, &feature),
            if cfg!(target_os = "macos") {
                vec![APPLICATION_TEXT_ENTRY_FEATURE.to_owned()]
            } else {
                Vec::new()
            }
        );
    }

    #[test]
    fn native_editing_feature_requires_an_authenticated_mac_adapter() {
        for kind in [wire::ClientKind::Diagnostic, wire::ClientKind::Browser] {
            assert!(
                negotiate_features(kind as i32, &[APPLICATION_EDITING_FEATURE.into()]).is_empty()
            );
        }
        assert_eq!(
            negotiate_features(
                wire::ClientKind::Macos as i32,
                &[APPLICATION_EDITING_FEATURE.into()]
            )
            .len(),
            usize::from(cfg!(target_os = "macos"))
        );
    }

    #[test]
    fn native_window_feature_requires_an_authenticated_mac_adapter() {
        for kind in [wire::ClientKind::Diagnostic, wire::ClientKind::Browser] {
            assert!(
                negotiate_features(kind as i32, &[APPLICATION_WINDOW_FEATURE.into()]).is_empty()
            );
        }
        assert_eq!(
            negotiate_features(
                wire::ClientKind::Macos as i32,
                &[APPLICATION_WINDOW_FEATURE.into()]
            )
            .len(),
            usize::from(cfg!(target_os = "macos"))
        );
        assert!(negotiate_features(wire::ClientKind::Macos as i32, &[]).is_empty());
    }

    #[test]
    fn current_formula_context_requires_a_mac_adapter() {
        let feature = crate::screen_formula::FEATURE.to_owned();
        for kind in [wire::ClientKind::Browser, wire::ClientKind::Diagnostic] {
            assert!(negotiate_features(kind as i32, std::slice::from_ref(&feature)).is_empty());
        }
        let offered = negotiate_features(wire::ClientKind::Macos as i32, std::slice::from_ref(&feature));
        assert_eq!(offered.contains(&feature), cfg!(target_os = "macos"));
    }

    #[test]
    fn application_context_feature_requires_a_mac_adapter() {
        let feature = vec![crate::application_context::FEATURE.to_owned()];
        for kind in [wire::ClientKind::Browser,wire::ClientKind::Diagnostic] {
            assert!(negotiate_features(kind as i32,&feature).is_empty());
        }
        assert_eq!(negotiate_features(wire::ClientKind::Macos as i32,&feature).len(),usize::from(cfg!(target_os="macos")));
        assert!(negotiate_features(wire::ClientKind::Macos as i32,&[]).is_empty());
    }

    #[test]
    fn verified_browser_tab_creation_is_negotiated_only_from_the_browser_companion() {
        let feature = vec![BROWSER_TAB_OPENING_FEATURE.to_owned()];
        assert_eq!(
            negotiate_features(wire::ClientKind::Macos as i32, &feature),
            Vec::<String>::new()
        );
        assert_eq!(
            negotiate_features(wire::ClientKind::Browser as i32, &feature),
            if cfg!(target_os = "macos") {
                feature
            } else {
                Vec::new()
            }
        );
    }

    #[test]
    fn chrome_download_observation_requires_a_browser_connection_with_both_features() {
        let watch = crate::browser_download::FEATURE.to_owned();
        let both = vec![watch.clone(), BROWSER_TAB_OPENING_FEATURE.to_owned()];
        assert!(negotiate_features(wire::ClientKind::Macos as i32, &both).is_empty());
        assert!(negotiate_features(wire::ClientKind::Browser as i32, &[watch]).is_empty());
        assert_eq!(
            negotiate_features(wire::ClientKind::Browser as i32, &both),
            if cfg!(target_os = "macos") { both } else { vec![] },
        );
    }

    #[test]
    fn form_continuation_requires_the_chrome_page_companion() {
        let form = crate::browser_form::FEATURE.to_owned();
        let both = vec![form.clone(), BROWSER_TAB_OPENING_FEATURE.to_owned()];
        assert!(negotiate_features(wire::ClientKind::Macos as i32, &both).is_empty());
        assert!(negotiate_features(wire::ClientKind::Browser as i32, &[form]).is_empty());
        assert_eq!(
            negotiate_features(wire::ClientKind::Browser as i32, &both),
            if cfg!(target_os = "macos") { both } else { vec![] },
        );
    }

    #[test]
    fn setup_checks_require_native_role_and_both_configuration_features() {
        let required = [
            SETUP_CHECKS_FEATURE,
            MODEL_CONFIGURATION_FEATURE,
            WORLD_MODEL_FEATURE,
        ];
        for mask in 0..8 {
            let features = required
                .iter()
                .enumerate()
                .filter(|(index, _)| mask & (1 << index) != 0)
                .map(|(_, feature)| (*feature).to_owned())
                .collect::<Vec<_>>();
            for kind in [
                wire::ClientKind::Macos,
                wire::ClientKind::Browser,
                wire::ClientKind::Diagnostic,
            ] {
                assert_eq!(
                    negotiate_features(kind as i32, &features)
                        .iter()
                        .any(|feature| feature == SETUP_CHECKS_FEATURE),
                    mask == 7 && kind == wire::ClientKind::Macos && cfg!(target_os = "macos")
                );
            }
        }
    }

    #[test]
    fn setup_cancellation_requires_v2_native_role_and_configuration_dependencies() {
        let required = [
            SETUP_CANCELLATION_FEATURE,
            MODEL_CONFIGURATION_FEATURE,
            WORLD_MODEL_FEATURE,
        ];
        for mask in 0..8 {
            let features = required
                .iter()
                .enumerate()
                .filter(|(index, _)| mask & (1 << index) != 0)
                .map(|(_, feature)| (*feature).to_owned())
                .collect::<Vec<_>>();
            for kind in [
                wire::ClientKind::Macos,
                wire::ClientKind::Browser,
                wire::ClientKind::Diagnostic,
            ] {
                assert_eq!(
                    negotiate_features(kind as i32, &features)
                        .iter()
                        .any(|feature| feature == SETUP_CANCELLATION_FEATURE),
                    mask == 7 && kind == wire::ClientKind::Macos && cfg!(target_os = "macos")
                );
            }
        }
        assert!(
            !negotiate_features(
                wire::ClientKind::Macos as i32,
                &[
                    SETUP_CHECKS_FEATURE.into(),
                    MODEL_CONFIGURATION_FEATURE.into(),
                    WORLD_MODEL_FEATURE.into()
                ]
            )
            .iter()
            .any(|feature| feature == SETUP_CANCELLATION_FEATURE)
        );
    }

    #[tokio::test]
    async fn setup_checks_are_rejected_before_storage_when_not_negotiated() {
        use std::sync::atomic::Ordering;
        let data = tempfile::tempdir().unwrap();
        let vault = Arc::new(ModelConfigurationVault::default());
        let core = SageCore::new_with_secret_store(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            vault.clone(),
        )
        .unwrap();
        let baseline = vault.calls.load(Ordering::SeqCst);
        let (mut client, server) = tokio::io::duplex(16 * 1024);
        let session = tokio::spawn(handle_connection(
            server,
            core.clone(),
            Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32]))),
        ));
        handshake_with_features(&mut client, wire::ClientKind::Macos, &[7; 32], &[]).await;
        let mut commands = vec![
            wire::ui_command::Command::SubmitTask(wire::SubmitTask {
                model_connection_check: true,
                source: wire::InputSource::Typed as i32,
                ..Default::default()
            }),
            wire::ui_command::Command::SubmitTask(wire::SubmitTask {
                setup_folder_check: true,
                source: wire::InputSource::Typed as i32,
                ..Default::default()
            }),
            wire::ui_command::Command::SubmitTask(wire::SubmitTask {
                expected_model_revision: 1,
                ..Default::default()
            }),
        ];
        for operation in [
            "check_setup_accessibility",
            "check_setup_browser",
            "cancel_setup_check",
        ] {
            commands.push(wire::ui_command::Command::WorldModelCommand(
                wire::WorldModelCommand {
                    id: Uuid::new_v4().to_string(),
                    operation: operation.into(),
                    ..Default::default()
                },
            ));
        }
        for (index, command) in commands.into_iter().enumerate() {
            let request_id = Uuid::new_v4().to_string();
            write_frame(
                &mut client,
                &frame(
                    index as u64 + 2,
                    wire::frame::Payload::UiCommand(wire::UiCommand {
                        request_id: request_id.clone(),
                        command: Some(command),
                    }),
                ),
            )
            .await
            .unwrap();
            let response = model_configuration_reply(&mut client, &request_id).await;
            let Some(wire::core_event::Event::Error(error)) = response.event else {
                panic!("setup feature rejection expected")
            };
            assert!(error.message.contains(if index == 5 {
                SETUP_CANCELLATION_FEATURE
            } else {
                SETUP_CHECKS_FEATURE
            }));
            assert_eq!(
                vault.calls.load(Ordering::SeqCst),
                baseline,
                "unnegotiated checks cannot open local secrets or storage"
            );
        }
        drop(client);
        assert!(
            timeout(Duration::from_secs(2), session)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn native_activation_feature_requires_a_mac_adapter() {
        for feature in [APPLICATION_ACTIVATION_FEATURE, APPLICATION_TOGGLE_FEATURE] {
            let features = vec![feature.to_owned()];
            for client in [wire::ClientKind::Diagnostic, wire::ClientKind::Browser] {
                assert!(negotiate_features(client as i32, &features).is_empty());
            }
            assert_eq!(
                negotiate_features(wire::ClientKind::Macos as i32, &features),
                if cfg!(target_os = "macos") {
                    features
                } else {
                    vec![]
                }
            );
        }
    }

    #[tokio::test]
    async fn legacy_provider_commands_cannot_persist_or_echo_credentials() {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();

        let save = wire::UiCommand {
            request_id: "legacy-provider-save".into(),
            command: Some(wire::ui_command::Command::SaveProviderSettings(
                wire::SaveProviderSettings {
                    role: "reasoning".into(),
                    provider: "external".into(),
                    model: "remote-model".into(),
                    endpoint: "https://provider.invalid".into(),
                    api_key: "sk-test-secret".into(),
                    remove_saved_key: false,
                    native_authentication_satisfied: false,
                },
            )),
        };
        let error = handle_command(&core, save).await.unwrap_err();
        assert!(matches!(error, CoreError::PolicyDenied(_)));
        assert!(!error.to_string().contains("sk-test-secret"));
        assert!(!error.to_string().contains("provider.invalid"));

        let probe = wire::UiCommand {
            request_id: "legacy-provider-probe".into(),
            command: Some(wire::ui_command::Command::TestProviderConnection(
                wire::TestProviderConnection {
                    role: "reasoning".into(),
                    provider: "external".into(),
                    model: "remote-model".into(),
                    endpoint: "https://provider.invalid".into(),
                    api_key: "sk-test-secret".into(),
                },
            )),
        };
        let event = handle_command(&core, probe)
            .await
            .unwrap()
            .expect("legacy clients receive a terminal compatibility event");
        let Some(wire::core_event::Event::ProviderConnectionResult(result)) = event.event else {
            panic!("provider probe compatibility event is missing");
        };
        assert!(!result.success);
        assert_eq!(result.request_id, "legacy-provider-probe");
        assert!(result.provider.is_empty());
        assert!(result.model.is_empty());
        assert!(!result.message.contains("sk-test-secret"));
        assert!(!result.message.contains("provider.invalid"));
    }

    #[test]
    fn model_configuration_is_negotiated_only_with_a_supported_mac_client() {
        let features = vec![MODEL_CONFIGURATION_FEATURE.to_owned()];
        for client in [wire::ClientKind::Diagnostic, wire::ClientKind::Browser] {
            assert!(negotiate_features(client as i32, &features).is_empty());
        }
        assert_eq!(
            negotiate_features(wire::ClientKind::Macos as i32, &features),
            if cfg!(target_os = "macos") {
                features
            } else {
                vec![]
            }
        );
    }

    #[derive(Default)]
    struct ModelConfigurationVault {
        memory: crate::secrets::testing::MemorySecretStore,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl crate::secrets::SecretStore for ModelConfigurationVault {
        fn get(&self, account: &str) -> CoreResult<Option<SecretBytes>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::secrets::SecretStore::get(&self.memory, account)
        }
        fn set(&self, account: &str, key: &SecretBytes) -> CoreResult<()> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::secrets::SecretStore::set(&self.memory, account, key)
        }
        fn delete(&self, account: &str) -> CoreResult<()> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::secrets::SecretStore::delete(&self.memory, account)
        }
    }

    async fn model_configuration_reply(
        client: &mut tokio::io::DuplexStream,
        request_id: &str,
    ) -> wire::CoreEvent {
        model_configuration_reply_before(client, request_id, Duration::from_secs(3)).await
    }

    async fn model_configuration_reply_before(
        client: &mut tokio::io::DuplexStream,
        request_id: &str,
        deadline: Duration,
    ) -> wire::CoreEvent {
        timeout(deadline, async {
            loop {
                if let Some(wire::frame::Payload::CoreEvent(event)) =
                    read_frame(client).await.unwrap().payload
                {
                    let matches = match event.event.as_ref() {
                        Some(wire::core_event::Event::ModelConfigurationState(state)) => {
                            state.request_id == request_id
                        }
                        Some(wire::core_event::Event::Error(error)) => {
                            error.request_id == request_id
                        }
                        _ => false,
                    };
                    if matches {
                        return event;
                    }
                }
            }
        })
        .await
        .expect("model configuration command did not settle")
    }

    #[cfg(all(target_os = "macos", feature = "qwen35-worker-generate"))]
    #[tokio::test]
    #[ignore = "requires a sandbox-signed inference worker and supported signed local GGUF"]
    async fn model_configuration_ipc_loads_native_package_for_a_chat_task() {
        use wire::model_configuration_command::Operation;

        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new_with_secret_store(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            Arc::new(ModelConfigurationVault::default()),
        ).unwrap();
        let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32])));
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let session = tokio::spawn(handle_connection(server, core.clone(), auth));
        let features = vec![MODEL_CONFIGURATION_FEATURE.to_owned()];
        assert_eq!(handshake_with_features(&mut client, wire::ClientKind::Macos, &[7; 32], &features).await.negotiated_features, features);

        let request_id = Uuid::new_v4().to_string();
        let directory = std::env::var("SAGE_QWEN35_SIGNED_PACKAGE_DIR").unwrap();
        write_frame(&mut client, &frame(2, wire::frame::Payload::UiCommand(wire::UiCommand {
            request_id: request_id.clone(),
            command: Some(wire::ui_command::Command::ModelConfigurationCommand(wire::ModelConfigurationCommand {
                operation: Some(Operation::ImportNativePackage(wire::ImportNativeModelPackage {expected_revision: 0, directory: directory.clone()}))
            }))
        }))).await.unwrap();
        let reply = model_configuration_reply_before(&mut client, &request_id, Duration::from_secs(120)).await;
        assert!(!format!("{reply:?}").contains(&directory));
        let Some(wire::core_event::Event::ModelConfigurationState(view)) = reply.event else {
            panic!("The signed local model did not load: {reply:?}");
        };
        assert_eq!(view.revision, 1);
        assert_eq!(view.selection, wire::ModelSelectionKind::ModelSelectionNativePackage as i32);
        assert!(view.native_package_saved && view.native_import_available);
        assert_eq!(core.model_configuration().descriptor().id, "sage-local-qwen35");

        // Drain events while Core processes a regular chat task.
        let reader = tokio::spawn(async move {
            while read_frame(&mut client).await.is_ok() {}
        });
        for (question, expected) in [
            ("Answer in one short sentence. Which animal makes a meowing sound?", "cat"),
            ("Answer in one short sentence. What is the capital of France?", "paris"),
            ("What is 17 plus 6? Please answer in a complete sentence.", "23"),
        ] {
            let id = core.submit_task(question).await.unwrap();
            let task = timeout(Duration::from_secs(180), async {
                let mut last = None;
                loop {
                    let task = core.get_task(id).await.unwrap();
                    let progress = (task.status, task.tool_selection_rounds, task.actions.len());
                    if last != Some(progress) {
                        eprintln!("Native chat task state {:?}", progress);
                        last = Some(progress);
                    }
                    if task.status.is_terminal() {
                        return task;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }).await.expect("The native model chat did not settle");
            assert_eq!(task.status, crate::domain::TaskStatus::Answered, "{task:?}");
            assert!(task.actions.is_empty() && task.tool_results.is_empty());
            let answer = task.final_outcome.unwrap();
            assert!(answer.to_lowercase().contains(expected) && !answer.to_lowercase().contains("no animal"), "{question}: {answer}");
            eprintln!("Native Settings and chat answer: {answer}");
        }
        reader.abort();
        let _ = session.await;
    }

    #[tokio::test]
    async fn model_configuration_ipc_requires_negotiation_and_returns_metadata_only() {
        use std::sync::atomic::Ordering;
        if !cfg!(target_os = "macos") {
            return;
        }
        for negotiate in [false, true] {
            let data = tempfile::tempdir().unwrap();
            let vault = Arc::new(ModelConfigurationVault::default());
            let core = SageCore::new_with_secret_store(
                crate::config::CoreConfig::for_test(data.path()),
                Arc::new(UnconfiguredModelProvider),
                vault.clone(),
            )
            .unwrap();
            let baseline = vault.calls.load(Ordering::SeqCst);
            let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32])));
            let (mut client, server) = tokio::io::duplex(16 * 1024);
            let session = tokio::spawn(handle_connection(server, core.clone(), auth));
            let features = if negotiate {
                vec![MODEL_CONFIGURATION_FEATURE.to_owned()]
            } else {
                vec![]
            };
            let result =
                handshake_with_features(&mut client, wire::ClientKind::Macos, &[7; 32], &features)
                    .await;
            assert_eq!(result.negotiated_features, features);
            let id = Uuid::new_v4().to_string();
            let save_request = Uuid::new_v4().to_string();
            let remove_request = Uuid::new_v4().to_string();
            let save = wire::SaveModelConnection {
                connection_id: id.clone(),
                expected_revision: 0,
                name: "IPC fixture".into(),
                model: "fixture-model".into(),
                base_url: "https://example.com/v1".into(),
                api_key: "fixture-ipc-key-canary".into(),
                select: true,
            };
            write_frame(
                &mut client,
                &frame(
                    2,
                    wire::frame::Payload::UiCommand(wire::UiCommand {
                        request_id: save_request.clone(),
                        command: Some(wire::ui_command::Command::ModelConfigurationCommand(
                            wire::ModelConfigurationCommand {
                                operation: Some(
                                    wire::model_configuration_command::Operation::Save(save),
                                ),
                            },
                        )),
                    }),
                ),
            )
            .await
            .unwrap();
            let response = model_configuration_reply(&mut client, &save_request).await;
            assert!(!format!("{response:?}").contains("fixture-ipc-key-canary"));
            if negotiate {
                let Some(wire::core_event::Event::ModelConfigurationState(state)) = response.event
                else {
                    panic!("metadata expected");
                };
                assert_eq!(state.revision, 1);
                assert_eq!(state.selected_connection_id, id);
                assert_eq!(state.connections.len(), 1);
                assert!(vault.calls.load(Ordering::SeqCst) > baseline);
                write_frame(
                    &mut client,
                    &frame(
                        3,
                        wire::frame::Payload::UiCommand(wire::UiCommand {
                            request_id: remove_request.clone(),
                            command: Some(wire::ui_command::Command::ModelConfigurationCommand(
                                wire::ModelConfigurationCommand {
                                    operation: Some(
                                        wire::model_configuration_command::Operation::Remove(
                                            wire::RemoveModelConnection {
                                                connection_id: id,
                                                expected_revision: state.revision,
                                            },
                                        ),
                                    ),
                                },
                            )),
                        }),
                    ),
                )
                .await
                .unwrap();
                let removed = model_configuration_reply(&mut client, &remove_request).await;
                let Some(wire::core_event::Event::ModelConfigurationState(state)) = removed.event
                else {
                    panic!("removal metadata expected");
                };
                assert!(state.connections.is_empty());
                assert_eq!(
                    state.selection,
                    wire::ModelSelectionKind::ModelSelectionDisabled as i32
                );
                assert_eq!(state.pending_credential_cleanup, 0);
            } else {
                let Some(wire::core_event::Event::Error(error)) = response.event else {
                    panic!("feature rejection expected");
                };
                assert!(error.message.contains(MODEL_CONFIGURATION_FEATURE));
                assert_eq!(
                    vault.calls.load(Ordering::SeqCst),
                    baseline,
                    "unnegotiated input cannot reach the key vault"
                );
                assert_eq!(core.model_configuration().view().unwrap().revision, 0);
            }
            drop(client);
            assert!(
                timeout(Duration::from_secs(2), session)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn model_configuration_rejects_oversized_credentials_without_vault_access_or_echo() {
        let data = tempfile::tempdir().unwrap();
        let vault = Arc::new(ModelConfigurationVault::default());
        let core = SageCore::new_with_secret_store(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            vault.clone(),
        )
        .unwrap();
        let baseline = vault.calls.load(std::sync::atomic::Ordering::SeqCst);
        let error = handle_model_configuration(
            &core,
            "oversized-key".into(),
            wire::ModelConfigurationCommand {
                operation: Some(wire::model_configuration_command::Operation::Save(
                    wire::SaveModelConnection {
                        connection_id: String::new(),
                        expected_revision: 0,
                        name: String::new(),
                        model: String::new(),
                        base_url: String::new(),
                        api_key: "sensitive-fixture-canary".repeat(200),
                        select: false,
                    },
                )),
            },
        )
        .await
        .unwrap_err();
        assert!(!error.to_string().contains("sensitive-fixture-canary"));
        assert_eq!(
            vault.calls.load(std::sync::atomic::Ordering::SeqCst),
            baseline
        );
    }

    #[tokio::test]
    async fn peer_discovery_ipc_rejects_unbounded_scan_before_key_store_access() {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let command = wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::PeerCommand(wire::PeerCommand {
                command: Some(wire::peer_command::Command::Discover(
                    wire::PeerDiscoveryRequest {
                        interface_ipv4: std::net::Ipv4Addr::LOCALHOST.to_string(),
                        scan_duration_ms: 0,
                    },
                )),
            })),
        };

        assert!(matches!(
            handle_command(&core, command).await,
            Err(CoreError::InvalidAction(_))
        ));
    }

    #[tokio::test]
    async fn negotiated_peer_discovery_returns_only_loopback_candidates_over_ipc() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new_with_secret_store(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            Arc::new(crate::secrets::testing::MemorySecretStore::default()),
        )
        .unwrap();
        let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32])));
        let (mut client, server) = tokio::io::duplex(8_192);
        let session = tokio::spawn(handle_connection(server, core.clone(), auth));
        let supported = vec![
            SAGE_PEER_DISCOVERY_FEATURE.to_owned(),
            WORLD_MODEL_FEATURE.to_owned(),
        ];
        let result =
            handshake_with_features(&mut client, wire::ClientKind::Macos, &[7; 32], &supported)
                .await;
        assert_eq!(result.negotiated_features, supported);

        write_frame(
            &mut client,
            &frame(
                2,
                wire::frame::Payload::UiCommand(wire::UiCommand {
                    request_id: Uuid::new_v4().to_string(),
                    command: Some(wire::ui_command::Command::PeerCommand(wire::PeerCommand {
                        command: Some(wire::peer_command::Command::Discover(
                            wire::PeerDiscoveryRequest {
                                interface_ipv4: std::net::Ipv4Addr::LOCALHOST.to_string(),
                                scan_duration_ms: 100,
                            },
                        )),
                    })),
                }),
            ),
        )
        .await
        .unwrap();

        let response = timeout(Duration::from_secs(3), async {
            loop {
                if let Some(wire::frame::Payload::CoreEvent(event)) =
                    read_frame(&mut client).await.unwrap().payload
                    && let Some(wire::core_event::Event::PeerDiscoveryState(state)) = event.event
                {
                    break state;
                }
            }
        })
        .await
        .expect("peer discovery IPC response timed out");
        assert_eq!(
            response.interface_ipv4,
            std::net::Ipv4Addr::LOCALHOST.to_string()
        );
        assert!(response.candidates.is_empty());

        drop(client);
        assert!(
            timeout(Duration::from_secs(2), session)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn peer_discovery_request_is_rejected_without_feature_negotiation() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32])));
        let (mut client, server) = tokio::io::duplex(8_192);
        let session = tokio::spawn(handle_connection(server, core, auth));
        let result = handshake(&mut client, wire::ClientKind::Macos, &[7; 32]).await;
        assert!(
            !result
                .negotiated_features
                .iter()
                .any(|feature| feature == SAGE_PEER_DISCOVERY_FEATURE)
        );

        write_frame(
            &mut client,
            &frame(
                2,
                wire::frame::Payload::UiCommand(wire::UiCommand {
                    request_id: Uuid::new_v4().to_string(),
                    command: Some(wire::ui_command::Command::PeerCommand(wire::PeerCommand {
                        command: Some(wire::peer_command::Command::Discover(
                            wire::PeerDiscoveryRequest {
                                interface_ipv4: String::new(),
                                scan_duration_ms: 1_000,
                            },
                        )),
                    })),
                }),
            ),
        )
        .await
        .unwrap();

        let response = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(wire::frame::Payload::CoreEvent(event)) =
                    read_frame(&mut client).await.unwrap().payload
                    && let Some(wire::core_event::Event::Error(error)) = event.event
                {
                    break error;
                }
            }
        })
        .await
        .expect("unnegotiated peer discovery command did not receive an error");
        assert!(response.message.contains(SAGE_PEER_DISCOVERY_FEATURE));

        drop(client);
        assert!(
            timeout(Duration::from_secs(2), session)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn peer_pairing_is_rejected_for_discovery_only_clients() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![9; 32])));
        let (mut client, server) = tokio::io::duplex(8_192);
        let session = tokio::spawn(handle_connection(server, core, auth));
        let discovery_only = vec![SAGE_PEER_DISCOVERY_FEATURE.to_owned()];
        let result = handshake_with_features(
            &mut client,
            wire::ClientKind::Macos,
            &[9; 32],
            &discovery_only,
        )
        .await;
        assert_eq!(result.negotiated_features, discovery_only);

        write_frame(
            &mut client,
            &frame(
                2,
                wire::frame::Payload::UiCommand(wire::UiCommand {
                    request_id: Uuid::new_v4().to_string(),
                    command: Some(wire::ui_command::Command::PeerCommand(wire::PeerCommand {
                        command: Some(wire::peer_command::Command::CreateInvitation(
                            wire::PeerPairingInvitationRequest::default(),
                        )),
                    })),
                }),
            ),
        )
        .await
        .unwrap();
        let error = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(wire::frame::Payload::CoreEvent(event)) =
                    read_frame(&mut client).await.unwrap().payload
                    && let Some(wire::core_event::Event::Error(error)) = event.event
                {
                    break error;
                }
            }
        })
        .await
        .expect("unnegotiated peer pairing did not receive an error");
        assert!(error.message.contains(SAGE_PEER_PAIRING_FEATURE));
        drop(client);
        assert!(
            timeout(Duration::from_secs(2), session)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn companion_negotiation_requires_native_pairing_and_never_grants_it_to_other_roles() {
        let features=vec![crate::companion_sessions::FEATURE.to_owned(),SAGE_PEER_DISCOVERY_FEATURE.to_owned(),SAGE_PEER_PAIRING_FEATURE.to_owned()];
        for kind in [wire::ClientKind::Browser,wire::ClientKind::Diagnostic] {
            assert!(!negotiate_features(kind as i32,&features).iter().any(|feature|feature==crate::companion_sessions::FEATURE));
        }
        assert!(!negotiate_features(wire::ClientKind::Macos as i32,&features[..1]).iter().any(|feature|feature==crate::companion_sessions::FEATURE));
        assert_eq!(negotiate_features(wire::ClientKind::Macos as i32,&features).iter().any(|feature|feature==crate::companion_sessions::FEATURE),cfg!(target_os="macos"));
    }

    #[test]
    fn direct_companion_pairing_requires_its_native_feature_and_detects_both_routes() {
        let features = [
            crate::companion_sessions::FEATURE,
            crate::companion_sessions::RECONNECT_FEATURE,
            SAGE_PEER_DISCOVERY_FEATURE,
            SAGE_PEER_PAIRING_FEATURE,
            DIRECT_COMPANION_PAIRING_FEATURE,
        ]
        .map(str::to_owned);
        let direct = |client, offered: &[String]| {
            negotiate_features(client as i32, offered)
                .iter()
                .any(|name| name == DIRECT_COMPANION_PAIRING_FEATURE)
        };
        assert_eq!(
            direct(wire::ClientKind::Macos, &features),
            cfg!(target_os = "macos")
        );
        assert!(!direct(wire::ClientKind::Macos, &features[..3]));
        assert!(!direct(wire::ClientKind::Macos, &features[3..]));
        assert!(!direct(wire::ClientKind::Browser, &features));
        assert!(!direct(wire::ClientKind::Diagnostic, &features));
        let reconnect = |client, offered: &[String]| {
            negotiate_features(client as i32, offered)
                .iter()
                .any(|name| name == crate::companion_sessions::RECONNECT_FEATURE)
        };
        assert_eq!(reconnect(wire::ClientKind::Macos, &features), cfg!(target_os = "macos"));
        assert!(!reconnect(wire::ClientKind::Macos, &features[..3]));
        assert!(!reconnect(wire::ClientKind::Browser, &features));
        let command = |command| wire::UiCommand {
            command: Some(wire::ui_command::Command::PeerCommand(wire::PeerCommand {
                command: Some(command),
            })),
            ..Default::default()
        };
        use wire::peer_command::Command::{CreateInvitation, JoinInvitation};
        assert!(requires_direct_companion_pairing(&command(
            CreateInvitation(wire::PeerPairingInvitationRequest {
                direct_companion: true,
                ..Default::default()
            })
        )));
        assert!(!requires_direct_companion_pairing(&command(
            CreateInvitation(wire::PeerPairingInvitationRequest::default())
        )));
        assert!(requires_direct_companion_pairing(&command(JoinInvitation(
            wire::PeerPairingJoinRequest {
                qr_payload: format!("{}fixture", sage_peer::DIRECT_PAIRING_PREFIX),
                ..Default::default()
            }
        ))));
        assert!(!requires_direct_companion_pairing(&command(
            JoinInvitation(wire::PeerPairingJoinRequest {
                qr_payload: "legacy-fixture".into(),
                ..Default::default()
            })
        )));
    }

    #[tokio::test]
    #[ignore = "requires a real private IPv4 interface on this host"]
    async fn direct_companion_native_ipc_pairs_and_transfers_on_private_interface() {
        use serde_json::{Value, json};
        use wire::core_event::Event;
        use wire::peer_command::Command as Peer;
        use wire::ui_command::Command as Ui;

        struct Client {
            stream: tokio::io::DuplexStream,
            sequence: u64,
        }
        impl Client {
            async fn send(&mut self, command: Ui) -> String {
                let request_id = Uuid::new_v4().to_string();
                write_frame(
                    &mut self.stream,
                    &frame(
                        self.sequence,
                        wire::frame::Payload::UiCommand(wire::UiCommand {
                            request_id: request_id.clone(),
                            command: Some(command),
                        }),
                    ),
                )
                .await
                .unwrap();
                self.sequence += 1;
                request_id
            }
            async fn peer(&mut self, command: Peer) -> String {
                self.send(Ui::PeerCommand(wire::PeerCommand {
                    command: Some(command),
                }))
                .await
            }
            async fn transfer(&mut self, command: Value) -> String {
                self.send(Ui::CompanionCommand(wire::CompanionCommand {
                    json: serde_json::to_vec(&command).unwrap(),
                }))
                .await
            }
            async fn next<T>(&mut self, mut select: impl FnMut(Event) -> Option<T>) -> T {
                timeout(Duration::from_secs(5), async {
                    loop {
                        let response = read_frame(&mut self.stream).await.unwrap();
                        if let Some(wire::frame::Payload::CoreEvent(event)) = response.payload
                            && let Some(event) = event.event
                        {
                            if let Event::Error(error) = &event {
                                panic!("native IPC request failed: {}", error.message);
                            }
                            if let Some(value) = select(event) {
                                return value;
                            }
                        }
                    }
                })
                .await
                .expect("native exchange did not reach its expected state")
            }
            async fn pairing(&mut self, phase: &str) -> wire::PeerPairingState {
                self.next(|event| {
                    let Event::PeerPairingState(state) = event else {
                        return None;
                    };
                    assert_ne!(state.phase, "failed", "{}", state.detail);
                    (state.phase == phase).then_some(state)
                })
                .await
            }
            async fn confirmed(&mut self, challenge: &wire::PeerPairingState) {
                self.peer(Peer::Confirmation(wire::PeerPairingConfirmationResponse {
                    challenge_id: challenge.challenge_id.clone(),
                    approved: true,
                }))
                .await;
            }
            async fn sharing(&mut self, phase: &str, request: Option<&str>) -> Value {
                self.next(|event| {
                    let Event::CompanionState(state) = event else {
                        return None;
                    };
                    let value: Value = serde_json::from_str(&state.json).unwrap();
                    assert_ne!(value["phase"], "command_failed", "{value}");
                    (value["phase"] == phase && request.is_none_or(|id| id == state.request_id))
                        .then_some(value)
                })
                .await
            }
        }

        let interface = std::env::var("SAGE_DIRECT_PAIRING_TEST_IPV4")
            .expect("supply this Mac's private IPv4 interface");
        let features = [
            crate::companion_sessions::FEATURE,
            crate::companion_sessions::RECONNECT_FEATURE,
            SAGE_PEER_DISCOVERY_FEATURE,
            SAGE_PEER_PAIRING_FEATURE,
            DIRECT_COMPANION_PAIRING_FEATURE,
        ]
        .map(str::to_owned);
        let mut features = features;
        features.sort();
        let mut pairs = Vec::new();
        for key in [17_u8, 19] {
            let (data, core) = crate::preparation::tests::core();
            let (mut stream, server) = tokio::io::duplex(64 * 1024);
            let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![key; 32])));
            let server = tokio::spawn(handle_connection(server, core.clone(), auth));
            let result = handshake_with_features(
                &mut stream,
                wire::ClientKind::Macos,
                &[key; 32],
                &features,
            )
            .await;
            assert!(
                result
                    .negotiated_features
                    .contains(&DIRECT_COMPANION_PAIRING_FEATURE.to_string())
            );
            pairs.push((
                data,
                core,
                Client {
                    stream,
                    sequence: 2,
                },
                server,
            ));
        }
        let mut peers = pairs.into_iter();
        let (_a, core_a, mut a, server_a) = peers.next().unwrap();
        let (_b, core_b, mut b, server_b) = peers.next().unwrap();
        let id = a
            .peer(Peer::CreateInvitation(wire::PeerPairingInvitationRequest {
                interface_ipv4: interface.clone(),
                direct_companion: true,
            }))
            .await;
        let mut invitation = a.pairing("invitation").await;
        assert_eq!(invitation.request_id, id);
        let signed = sage_peer::DirectPairingQr::from_payload(
            &invitation.qr_payload,
            Utc::now().timestamp() as u64,
        )
        .unwrap();
        assert_eq!(signed.address().ip().to_string(), interface);
        assert_eq!(invitation.peer_id, signed.inviter().peer_id().as_bytes());
        let id = b
            .peer(Peer::JoinInvitation(wire::PeerPairingJoinRequest {
                peer_id: Vec::new(),
                qr_payload: std::mem::take(&mut invitation.qr_payload),
            }))
            .await;
        assert_eq!(b.pairing("connecting").await.request_id, id);
        let inviter = b.pairing("confirm_inviter").await;
        assert_eq!(inviter.peer_id, signed.inviter().peer_id().as_bytes());
        b.confirmed(&inviter).await;
        let (a_code, b_code) = tokio::join!(a.pairing("confirm_code"), b.pairing("confirm_code"));
        assert_eq!(a_code.authentication_code, b_code.authentication_code);
        assert!(!a_code.authentication_code.is_empty());
        a.confirmed(&a_code).await;
        b.confirmed(&b_code).await;
        let (a_peer, b_peer) = tokio::join!(a.pairing("paired"), b.pairing("paired"));
        assert_eq!(
            a_peer.peer_id,
            core_b
                .local_peer_identity()
                .await
                .unwrap()
                .peer_id()
                .as_bytes()
        );
        assert_eq!(b_peer.peer_id, inviter.peer_id);
        let (sender, receiver) = tokio::join!(a.sharing("ready", None), b.sharing("ready", None));
        assert!(sender["accepts_files"] == true && sender["accepts_https_links"] == true);
        let a_session = &sender["session_id"];
        let b_session = &receiver["session_id"];

        let artifacts = tempfile::tempdir().unwrap();
        let selected = artifacts
            .path()
            .canonicalize()
            .unwrap()
            .join("Selected fixture.txt");
        let file_bytes = b"Sage paired companion acceptance file\n".repeat(2000);
        std::fs::write(&selected, &file_bytes).unwrap();
        let link = "https://example.com/sage-companion-acceptance";
        for is_file in [false, true] {
            let command = if is_file {
                json!({"operation":"prepare_file","session_id":a_session,"path":selected})
            } else {
                json!({"operation":"prepare_link","session_id":a_session,"link":link})
            };
            let request = a.transfer(command).await;
            let prepared = a.sharing("prepared", Some(&request)).await;
            let offer = &prepared["offer"];
            a.transfer(json!({"operation":"approve_send","session_id":a_session,"transfer_id":offer["id"],"review_digest":offer["review_digest"]})).await;
            assert_eq!(b.sharing("incoming_review", None).await["offer"], *offer);
            b.transfer(json!({"operation":"review_receive","session_id":b_session,"transfer_id":offer["id"],"review_digest":offer["review_digest"],"approved":true})).await;
            let (receipt, received) = tokio::join!(
                a.sharing("receiver_reported_stored", None),
                b.sharing("received_verified", None)
            );
            assert_eq!(received["offer"], *offer);
            for key in ["sha256", "bytes"] {
                assert_eq!(receipt[key], offer[key]);
            }
            assert_eq!(receipt["transfer_id"], offer["id"]);
            let mut access = json!({"operation":"read_link","transfer_id":offer["id"],"sha256":offer["sha256"],"bytes":offer["bytes"]});
            let destination = selected.with_file_name("Received fixture.txt");
            if is_file {
                access["operation"] = json!("export_file");
                access["destination"] = json!(destination);
            }
            let request = b.transfer(access).await;
            let result = b
                .sharing(
                    if is_file {
                        "exported_verified"
                    } else {
                        "link_ready"
                    },
                    Some(&request),
                )
                .await;
            if is_file {
                assert_eq!(std::fs::read(&destination).unwrap(), file_bytes);
            } else {
                assert_eq!(result["link"], link);
            }
        }
        let request = b.transfer(json!({"operation":"list_received"})).await;
        assert_eq!(
            b.sharing("received_inbox", Some(&request)).await["total_items"],
            2
        );

        // Exercise a fresh native session using the two persisted trust records.
        a.transfer(json!({"operation":"disconnect","session_id":a_session}))
            .await;
        let _ = tokio::join!(a.sharing("closed", None), b.sharing("closed", None));
        let listener_request = Peer::StartReconnectListener(wire::PeerReconnectListenerRequest {
            interface_ipv4: interface.clone(),
        });
        let request = a.peer(listener_request.clone()).await;
        let listening = a.sharing("listener_started", Some(&request)).await;
        assert_eq!(listening["ipv4"], interface);
        let host_peer = signed.inviter().peer_id();
        assert_eq!(
            listening["service_name"],
            sage_companion::companion_service_name(host_peer)
        );
        assert_eq!(
            listening["service_type"],
            sage_companion::BONJOUR_SERVICE_TYPE
        );
        let listener_id = Uuid::parse_str(listening["listener_id"].as_str().unwrap()).unwrap();
        assert!(
            core_a
                .companion_sessions
                .stop_listener(Uuid::new_v4(), listener_id)
                .is_err()
        );
        let address = std::net::SocketAddrV4::new(
            interface.parse().unwrap(),
            listening["port"].as_u64().unwrap() as u16,
        );
        let responder = core_b.local_peer_identity().await.unwrap();
        let trust = core_b.paired_peer_trust(host_peer).await.unwrap().unwrap();
        let reconnected = sage_peer::reconnect_as_client(
            tokio::net::TcpStream::connect(address).await.unwrap(),
            &responder,
            trust,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let new_session = a.sharing("attached", None).await["session_id"].clone();
        assert_ne!(&new_session, a_session);

        let remote_dir = tempfile::Builder::new()
            .permissions(
                <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
            )
            .tempdir()
            .unwrap();
        let remote_inbox = sage_companion::SharedInbox::new(
            sage_companion::CompanionInbox::open(
                cap_std::fs::Dir::open_ambient_dir(remote_dir.path(), cap_std::ambient_authority())
                    .unwrap(),
                responder.peer_id(),
                sage_companion::InboxPolicy::default(),
            )
            .unwrap(),
        );
        let (remote, mut network) =
            sage_companion::spawn_session(reconnected.authenticated, remote_inbox.clone()).unwrap();
        a.sharing("ready", None).await;
        let link = "https://example.com/sage-after-reconnect";
        let request = a
            .transfer(json!({"operation":"prepare_link","session_id":new_session,"link":link}))
            .await;
        let prepared = a.sharing("prepared", Some(&request)).await;
        let offer = &prepared["offer"];
        a.transfer(json!({"operation":"approve_send","session_id":new_session,"transfer_id":offer["id"],"review_digest":offer["review_digest"]})).await;
        let incoming = timeout(Duration::from_secs(5), async {
            loop {
                if let sage_companion::SessionEvent::IncomingOffer { offer } =
                    network.recv().await.unwrap()
                {
                    break offer;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            offer["id"],
            json!(Uuid::from_bytes(*incoming.id().as_bytes()))
        );
        remote
            .review_receive(incoming.id(), incoming.review_digest(), true)
            .unwrap();
        let receipt = a.sharing("receiver_reported_stored", None).await;
        assert_eq!(receipt["sha256"], offer["sha256"]);
        assert_eq!(
            remote_inbox
                .open_received(incoming.id())
                .await
                .unwrap()
                .https_link()
                .unwrap()
                .as_str(),
            link
        );

        core_a
            .forget_paired_peer(responder.peer_id())
            .await
            .unwrap();
        a.sharing("closed", None).await;
        timeout(Duration::from_secs(5), remote.closed())
            .await
            .unwrap();
        assert!(
            sage_peer::reconnect_as_client(
                tokio::net::TcpStream::connect(address).await.unwrap(),
                &responder,
                core_b.paired_peer_trust(host_peer).await.unwrap().unwrap(),
                Duration::from_secs(5)
            )
            .await
            .is_err()
        );
        a.peer(Peer::StopReconnectListener(
            wire::PeerReconnectListenerStop {
                listener_id: listener_id.to_string(),
            },
        ))
        .await;
        assert_eq!(
            a.sharing("listener_stopped", None).await["listener_id"],
            json!(listener_id)
        );
        assert!(tokio::net::TcpStream::connect(address).await.is_err());

        let request = a.peer(listener_request).await;
        let second = a.sharing("listener_started", Some(&request)).await;
        let mut waiting = tokio::net::TcpStream::connect((
            interface.parse::<std::net::Ipv4Addr>().unwrap(),
            second["port"].as_u64().unwrap() as u16,
        ))
        .await
        .unwrap();
        core_a.stop_all_tasks().await.unwrap();
        assert_eq!(
            a.sharing("listener_stopped", None).await["listener_id"],
            second["listener_id"]
        );
        let mut closed = [0_u8; 1];
        let result = timeout(
            Duration::from_secs(2),
            tokio::io::AsyncReadExt::read(&mut waiting, &mut closed),
        )
        .await
        .unwrap();
        assert!(result.is_err() || result.unwrap() == 0);
        for core in [core_a, core_b] {
            let directory = core
                .device_directory_command(wire::DeviceDirectoryCommand {
                    operation: Some(wire::device_directory_command::Operation::List(true)),
                })
                .await
                .unwrap();
            assert!(
                directory
                    .default_for(crate::companion_devices::DeviceKind::Iphone)
                    .is_none()
            );
        }
        drop(a);
        drop(b);
        for server in [server_a, server_b] {
            assert!(
                timeout(Duration::from_secs(5), server)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn unnegotiated_native_companion_command_is_rejected_before_dispatch() {
        let data=tempfile::tempdir().unwrap();
        let core=SageCore::new(crate::config::CoreConfig::for_test(data.path()),Arc::new(UnconfiguredModelProvider)).unwrap();
        let auth=Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7;32])));
        let (mut client,server)=tokio::io::duplex(8192);let task=tokio::spawn(handle_connection(server,core.clone(),auth));
        handshake(&mut client,wire::ClientKind::Macos,&[7;32]).await;
        write_frame(&mut client,&frame(2,wire::frame::Payload::UiCommand(wire::UiCommand{
            request_id:Uuid::new_v4().to_string(),command:Some(wire::ui_command::Command::CompanionCommand(wire::CompanionCommand{json:br#"{"operation":"list"}"#.to_vec()})),
        }))).await.unwrap();
        let error=timeout(Duration::from_secs(2),async{loop{
            if let Some(wire::frame::Payload::CoreEvent(event))=read_frame(&mut client).await.unwrap().payload
                && let Some(wire::core_event::Event::Error(error))=event.event {break error;}
        }}).await.unwrap();
        assert!(error.message.contains(crate::companion_sessions::FEATURE));
        assert!(!data.path().join("companion-inbox").exists());drop(client);
        assert!(timeout(Duration::from_secs(2),task).await.unwrap().unwrap().is_err());
    }

    #[tokio::test]
    async fn negotiated_native_companion_list_uses_its_authenticated_owner_without_file_access() {
        if !cfg!(target_os="macos"){return;}
        let data=tempfile::tempdir().unwrap();
        let core=SageCore::new(crate::config::CoreConfig::for_test(data.path()),Arc::new(UnconfiguredModelProvider)).unwrap();
        let auth=Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7;32])));
        let (mut client,server)=tokio::io::duplex(8192);let task=tokio::spawn(handle_connection(server,core.clone(),auth));
        let features=vec![crate::companion_sessions::FEATURE.to_owned(),SAGE_PEER_DISCOVERY_FEATURE.to_owned(),SAGE_PEER_PAIRING_FEATURE.to_owned()];
        let authenticated=handshake_with_features(&mut client,wire::ClientKind::Macos,&[7;32],&features).await;
        assert!(authenticated.negotiated_features.iter().any(|feature|feature==crate::companion_sessions::FEATURE));
        let request_id=Uuid::new_v4().to_string();
        write_frame(&mut client,&frame(2,wire::frame::Payload::UiCommand(wire::UiCommand{
            request_id:request_id.clone(),command:Some(wire::ui_command::Command::CompanionCommand(wire::CompanionCommand{json:br#"{"operation":"list"}"#.to_vec()})),
        }))).await.unwrap();
        let state=timeout(Duration::from_secs(2),async{loop{
            if let Some(wire::frame::Payload::CoreEvent(event))=read_frame(&mut client).await.unwrap().payload
                && let Some(wire::core_event::Event::CompanionState(state))=event.event {break state;}
        }}).await.unwrap();
        assert_eq!(state.request_id,request_id);
        let value:serde_json::Value=serde_json::from_str(&state.json).unwrap();assert_eq!(value["phase"],"sessions");assert_eq!(value["sessions"],serde_json::json!([]));
        assert!(!data.path().join("companion-inbox").exists());drop(client);
        assert!(timeout(Duration::from_secs(2),task).await.unwrap().unwrap().is_err());
    }

    struct StalledConnectionTest;

    #[async_trait::async_trait]
    impl crate::model::ModelProvider for StalledConnectionTest {
        fn descriptor(&self) -> crate::model::ProviderDescriptor {
            crate::model::ModelProvider::descriptor(&UnconfiguredModelProvider)
        }
        async fn create_plan(
            &self,
            _: crate::model::PlanningContext,
        ) -> CoreResult<crate::domain::ActionGraph> {
            std::future::pending().await
        }
        async fn replan(
            &self,
            _: crate::model::ReplanContext,
        ) -> CoreResult<crate::domain::ActionGraph> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn stop_commits_while_authenticated_peer_does_not_read_outbound_frames() {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(StalledConnectionTest),
        )
        .unwrap();
        let task_id = core
            .submit_task("Wait for the fixture model")
            .await
            .unwrap();
        let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32])));
        let (mut client, server) = tokio::io::duplex(1024);
        let session = tokio::spawn(handle_connection(server, core.clone(), auth));
        let kind = wire::ClientKind::Macos;
        handshake(&mut client, kind, &[7; 32]).await;
        // This frame cannot fit in the client's unread buffer. The old server
        // awaited write_all here and never admitted the following Stop.
        core.events().publish(CoreEvent::new(
            Some(task_id),
            CoreEventKind::ModelResponse {
                text: "x".repeat(128 * 1024),
                finished: false,
            },
        ));
        tokio::task::yield_now().await;
        write_frame(
            &mut client,
            &frame(
                2,
                wire::frame::Payload::UiCommand(wire::UiCommand {
                    request_id: Uuid::new_v4().to_string(),
                    command: Some(wire::ui_command::Command::ControlTask(wire::ControlTask {
                        task_id: task_id.to_string(),
                        operation: wire::control_task::Operation::Cancel as i32,
                    })),
                }),
            ),
        )
        .await
        .unwrap();
        timeout(Duration::from_millis(500), async {
            loop {
                if core
                    .snapshot(true)
                    .await
                    .tasks
                    .iter()
                    .any(|task| task.id == task_id && task.status == TaskStatus::Cancelled)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Stop admission waited for the outbound reader");
        assert!(
            !session.is_finished(),
            "The session should still be waiting for the peer to read"
        );
        drop(client);
        assert!(
            timeout(Duration::from_secs(2), session)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn stop_and_ping_bypass_a_stalled_and_saturated_ordinary_lane() {
        let data = tempfile::tempdir().unwrap();
        let provider = Arc::new(StalledConnectionTest);
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            provider.clone(),
        )
        .unwrap();
        let task_id = core
            .submit_task("Wait for the fixture model")
            .await
            .unwrap();
        let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32])));
        let (mut client, server) = tokio::io::duplex(8192);
        let session = tokio::spawn(handle_connection(server, core.clone(), auth));
        let kind = wire::ClientKind::Macos;
        handshake(&mut client, kind, &[7; 32]).await;
        write_frame(
            &mut client,
            &frame(
                2,
                wire::frame::Payload::AdapterHello(wire::AdapterHello {
                    domain: "native".into(),
                    cancellation_protocol: 1,
                }),
            ),
        )
        .await
        .unwrap();
        write_frame(
            &mut client,
            &frame(
                3,
                wire::frame::Payload::UiCommand(wire::UiCommand {
                    request_id: Uuid::new_v4().to_string(),
                    command: Some(wire::ui_command::Command::WorldModelCommand(
                        wire::WorldModelCommand {
                            operation: "discover_current_application".into(),
                            ..Default::default()
                        },
                    )),
                }),
            ),
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(2), async {
            loop {
                if let Some(wire::frame::Payload::AdapterRequest(request)) =
                    read_frame(&mut client).await.unwrap().payload
                {
                    assert_eq!(request.operation, "discover_interface");
                    break;
                }
            }
        })
        .await
        .expect("The world-model command did not reach the native adapter");
        for sequence in 4..=20 {
            write_frame(
                &mut client,
                &frame(
                    sequence,
                    wire::frame::Payload::UiCommand(wire::UiCommand {
                        request_id: Uuid::new_v4().to_string(),
                        command: Some(wire::ui_command::Command::GetState(wire::GetState {
                            include_completed_tasks: true,
                        })),
                    }),
                ),
            )
            .await
            .unwrap();
        }
        let start = std::time::Instant::now();
        write_frame(
            &mut client,
            &frame(
                21,
                wire::frame::Payload::UiCommand(wire::UiCommand {
                    request_id: Uuid::new_v4().to_string(),
                    command: Some(wire::ui_command::Command::ControlTask(wire::ControlTask {
                        task_id: task_id.to_string(),
                        operation: wire::control_task::Operation::Cancel as i32,
                    })),
                }),
            ),
        )
        .await
        .unwrap();
        write_frame(
            &mut client,
            &frame(22, wire::frame::Payload::Ping(wire::Ping { value: 42 })),
        )
        .await
        .unwrap();
        timeout(Duration::from_millis(500), async {
            let mut overloaded = false;
            loop {
                match read_frame(&mut client).await.unwrap().payload {
                    Some(wire::frame::Payload::CoreEvent(event)) => {
                        if let Some(wire::core_event::Event::Error(error)) = event.event {
                            assert_eq!(error.code, "ipc_command_retryable");
                            overloaded = true;
                        }
                    }
                    Some(wire::frame::Payload::Pong(pong)) => {
                        assert_eq!(pong.value, 42);
                        assert!(overloaded);
                        break;
                    }
                    _ => {}
                }
            }
            loop {
                if core
                    .snapshot(true)
                    .await
                    .tasks
                    .iter()
                    .any(|task| task.id == task_id && task.status == TaskStatus::Cancelled)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Control waited behind the stalled provider command");
        eprintln!(
            "Fixture Stop committed and Ping replied in {:?} while the ordinary lane remained stalled",
            start.elapsed()
        );
        drop(client);
        assert!(
            timeout(Duration::from_secs(2), session)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    pub(super) async fn handshake(
        client: &mut tokio::io::DuplexStream,
        kind: wire::ClientKind,
        key: &[u8],
    ) -> wire::AuthenticationResult {
        handshake_with_features(client, kind, key, &[WORLD_MODEL_FEATURE.to_owned()]).await
    }

    async fn handshake_with_features(
        client: &mut tokio::io::DuplexStream,
        kind: wire::ClientKind,
        key: &[u8],
        supported_features: &[String],
    ) -> wire::AuthenticationResult {
        let challenge = read_frame(client).await.unwrap();
        let Some(wire::frame::Payload::ServerChallenge(challenge)) = challenge.payload else {
            panic!("challenge expected")
        };
        let proof = crate::ipc::authentication_proof_with_features(
            key,
            &challenge.nonce,
            &[2; 32],
            PROTOCOL_VERSION,
            kind as i32,
            "test",
            supported_features,
        )
        .unwrap();
        write_frame(
            client,
            &frame(
                1,
                wire::frame::Payload::ClientAuthenticate(wire::ClientAuthenticate {
                    client_kind: kind as i32,
                    client_version: "test".into(),
                    client_nonce: vec![2; 32],
                    proof: proof.to_vec(),
                    supported_features: supported_features.to_vec(),
                }),
            ),
        )
        .await
        .unwrap();
        let Some(wire::frame::Payload::AuthenticationResult(result)) =
            read_frame(client).await.unwrap().payload
        else {
            panic!("authentication expected")
        };
        assert_eq!(
            result.server_proof,
            crate::ipc::server_authentication_proof_with_features(
                key,
                &proof,
                &result.session_id,
                &result.negotiated_features,
            )
            .unwrap()
        );
        result
    }
    #[tokio::test]
    async fn worker_cancel_ack_and_late_reply_leave_the_authenticated_connection_usable() {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32])));
        let (mut client, server) = tokio::io::duplex(8192);
        let session = tokio::spawn(handle_connection(server, core.clone(), auth));
        let kind = wire::ClientKind::Macos;
        timeout(Duration::from_secs(2), async {
            handshake(&mut client, kind, &[7; 32]).await;
            write_frame(
                &mut client,
                &frame(
                    2,
                    wire::frame::Payload::AdapterHello(wire::AdapterHello {
                        domain: "native".into(),
                        cancellation_protocol: 1,
                    }),
                ),
            )
            .await
            .unwrap();
            while !core.adapters.available("native").await {
                tokio::task::yield_now().await;
            }
            let caller = core.clone();
            let operation = tokio::spawn(async move {
                caller
                    .adapters
                    .request("native", "reference", serde_json::json!({}))
                    .await
            });
            let Some(wire::frame::Payload::AdapterRequest(request)) =
                read_frame(&mut client).await.unwrap().payload
            else {
                panic!("Expected adapter request");
            };
            operation.abort();
            assert!(operation.await.unwrap_err().is_cancelled());
            let Some(wire::frame::Payload::AdapterCancel(cancel)) =
                read_frame(&mut client).await.unwrap().payload
            else {
                panic!("Expected priority cancellation");
            };
            assert_eq!(cancel.request_id, request.request_id);
            write_frame(
                &mut client,
                &frame(
                    3,
                    wire::frame::Payload::AdapterCancelAcknowledged(
                        wire::AdapterCancelAcknowledged {
                            request_id: request.request_id.clone(),
                        },
                    ),
                ),
            )
            .await
            .unwrap();
            write_frame(
                &mut client,
                &frame(
                    4,
                    wire::frame::Payload::AdapterResult(wire::AdapterResult {
                        request_id: request.request_id,
                        success: true,
                        json: "{}".into(),
                        ..Default::default()
                    }),
                ),
            )
            .await
            .unwrap();
            write_frame(
                &mut client,
                &frame(5, wire::frame::Payload::Ping(wire::Ping { value: 91 })),
            )
            .await
            .unwrap();
            assert!(matches!(
                read_frame(&mut client).await.unwrap().payload,
                Some(wire::frame::Payload::Pong(wire::Pong { value: 91 }))
            ));
        })
        .await
        .expect("Worker control or late result stalled the session");
        drop(client);
        assert!(
            timeout(Duration::from_secs(2), session)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }
    #[tokio::test]
    async fn authenticated_browser_cannot_send_ui_commands() {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let root = SecretBytes::new(vec![7; 32]);
        let key = super::super::auth::derive_browser_secret(&root);
        let auth = Arc::new(IpcAuthenticator::new(root));
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(handle_connection(server, core.clone(), auth));
        handshake(&mut client, wire::ClientKind::Browser, key.expose()).await;
        write_frame(
            &mut client,
            &frame(
                2,
                wire::frame::Payload::UiCommand(wire::UiCommand {
                    request_id: Uuid::new_v4().to_string(),
                    command: Some(wire::ui_command::Command::SubmitTask(wire::SubmitTask {
                        text: "unauthorized".into(),
                        ..Default::default()
                    })),
                }),
            ),
        )
        .await
        .unwrap();
        assert!(
            timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(core.snapshot(true).await.tasks.is_empty());
    }
    #[tokio::test]
    async fn lost_acceptance_receipt_can_be_retried_in_a_new_session() {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32])));
        let kind = wire::ClientKind::Macos;
        let command = wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::SubmitTask(wire::SubmitTask {
                text: "One accepted task".into(),
                ..Default::default()
            })),
        };
        let (mut first, server) = tokio::io::duplex(8192);
        let first_session = tokio::spawn(handle_connection(server, core.clone(), auth.clone()));
        handshake(&mut first, kind, &[7; 32]).await;
        write_frame(
            &mut first,
            &frame(2, wire::frame::Payload::UiCommand(command.clone())),
        )
        .await
        .unwrap();
        let original = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(task) = core.snapshot(true).await.tasks.first() {
                    break task.id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Acceptance reached storage, but the client never consumed the reply.
        drop(first);
        assert!(
            timeout(Duration::from_secs(2), first_session)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );

        let (mut second, server) = tokio::io::duplex(8192);
        let second_session = tokio::spawn(handle_connection(server, core.clone(), auth));
        handshake(&mut second, kind, &[7; 32]).await;
        for sequence in [2, 3] {
            write_frame(
                &mut second,
                &frame(sequence, wire::frame::Payload::UiCommand(command.clone())),
            )
            .await
            .unwrap();
            let receipt = timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(wire::frame::Payload::CoreEvent(event)) =
                        read_frame(&mut second).await.unwrap().payload
                        && let Some(wire::core_event::Event::TaskAccepted(receipt)) = event.event
                    {
                        break receipt;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(receipt.request_id, command.request_id);
            assert_eq!(receipt.task_id, original.to_string());
        }
        assert_eq!(core.snapshot(true).await.tasks.len(), 1);
        let mut conflicting = command;
        if let Some(wire::ui_command::Command::SubmitTask(ref mut request)) = conflicting.command {
            request.text = "Different effect".into();
        }
        write_frame(
            &mut second,
            &frame(4, wire::frame::Payload::UiCommand(conflicting)),
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(2), async {
            loop {
                if let Some(wire::frame::Payload::CoreEvent(event)) =
                    read_frame(&mut second).await.unwrap().payload
                    && let Some(wire::core_event::Event::Error(error)) = event.event
                {
                    assert!(error.message.contains("different content"));
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(core.snapshot(true).await.tasks.len(), 1);
        drop(second);
        assert!(
            timeout(Duration::from_secs(2), second_session)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn replayed_frame_is_rejected_after_a_valid_native_handshake() {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(vec![7; 32])));
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(handle_connection(server, core, auth));
        let kind = wire::ClientKind::Macos;
        handshake(&mut client, kind, &[7; 32]).await;
        let ping = frame(2, wire::frame::Payload::Ping(wire::Ping { value: 19 }));
        write_frame(&mut client, &ping).await.unwrap();
        assert!(matches!(
            read_frame(&mut client).await.unwrap().payload,
            Some(wire::frame::Payload::Pong(_))
        ));
        write_frame(&mut client, &ping).await.unwrap();
        assert!(
            timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }
}
