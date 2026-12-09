#![forbid(unsafe_code)]
//! Native messaging host. Browser output is restricted to pending adapter
//! replies. No browser payload can become a trusted UI command.
use sage_core::config::{CoreConfig, IpcEndpoint};
use sage_core::ipc::{authentication_proof_with_features, read_frame, write_frame};
use sage_core::secrets::load_browser_ipc_secret;
use sage_protocol::{PROTOCOL_VERSION, sage::ipc::v2 as wire};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

mod registration;
mod relay;
type HostResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("native host runtime");
    let result = runtime.block_on(run());
    // stdin uses a blocking system read. A disconnected core must not leave
    // its native host waiting indefinitely for another extension message.
    runtime.shutdown_timeout(std::time::Duration::from_millis(200));
    if let Err(error) = result {
        eprintln!("Sage browser connection failed: {error}");
        std::process::exit(1);
    }
}

async fn run() -> HostResult<()> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    if arguments
        .first()
        .is_some_and(|argument| argument == "--register")
    {
        return registration::command(&arguments);
    }
    let (config, origin) = host_configuration(arguments)?;
    let mut input = tokio::io::stdin();
    let supported_features = read_extension_hello(&mut input).await?;
    let extension = origin
        .strip_prefix("chrome-extension://")
        .and_then(|s| s.strip_suffix('/'))
        .ok_or("Invalid browser extension origin")?;
    if extension.len() != 32 || !extension.bytes().all(|b| (b'a'..=b'p').contains(&b)) {
        return Err("Invalid browser extension identifier".into());
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(config.data_dir.join("browser-host.json"))?)?;
    if !manifest["allowed_origins"]
        .as_array()
        .is_some_and(|origins| {
            origins
                .iter()
                .any(|allowed| allowed.as_str() == Some(&origin))
        })
    {
        return Err("Extension is not paired with Sage".into());
    }
    match config.ipc_endpoint {
        #[cfg(unix)]
        IpcEndpoint::UnixSocket(ref path) => {
            relay(
                tokio::net::UnixStream::connect(path).await?,
                &config.data_dir,
                supported_features,
                input,
            )
            .await
        }
    }
}

async fn read_extension_hello<I: AsyncRead + Unpin>(input: &mut I) -> HostResult<Vec<String>> {
    let length = input.read_u32_le().await? as usize;
    if length == 0 || length > 8192 {
        return Err("Invalid Chrome companion handshake size".into());
    }
    let mut bytes = vec![0; length];
    input.read_exact(&mut bytes).await?;
    let hello: Value = serde_json::from_slice(&bytes)?;
    if hello["type"] != "sage_browser_companion_hello" || hello["protocol_version"] != 1 {
        return Err("Unsupported Chrome companion handshake".into());
    }
    let features = hello["supported_features"]
        .as_array()
        .ok_or("Chrome companion omitted its supported features")?;
    let features = features.iter().map(Value::as_str).collect::<Option<Vec<_>>>()
        .ok_or("Chrome companion features must be strings")?;
    match features.as_slice() {
        ["browser_tab_opening_v2"]
        | [sage_core::browser_download::FEATURE, "browser_tab_opening_v2"]
        | [sage_core::browser_download::FILTER_FEATURE, sage_core::browser_download::FEATURE, "browser_tab_opening_v2"]
        | [sage_core::browser_download::HISTORY_FEATURE, sage_core::browser_download::FILTER_FEATURE, sage_core::browser_download::FEATURE, "browser_tab_opening_v2"]
        | [sage_core::browser_download::HISTORY_FEATURE, sage_core::browser_download::FEATURE, "browser_tab_opening_v2"] =>
            Ok(features.into_iter().map(str::to_owned).collect()),
        [sage_core::browser_download::HISTORY_FEATURE, sage_core::browser_download::FILTER_FEATURE,
            sage_core::browser_download::FEATURE, sage_core::browser_form::FEATURE, "browser_tab_opening_v2"] =>
            Ok(features.into_iter().map(str::to_owned).collect()),
        [sage_core::browser_download::HISTORY_FEATURE, sage_core::browser_download::FILTER_FEATURE,
            sage_core::browser_download::FEATURE, sage_core::browser_form::FEATURE,
            sage_core::workspace_capture::BROWSER_FEATURE, "browser_tab_opening_v2"] =>
            Ok(features.into_iter().map(str::to_owned).collect()),
        _ => Err("Unsupported Chrome companion features".into()),
    }
}

fn host_configuration(arguments: Vec<String>) -> HostResult<(CoreConfig, String)> {
    match arguments.as_slice() {
        [origin] => Ok((CoreConfig::platform_default()?, origin.clone())),
        [option, directory, origin] if option == "--data-dir" => {
            Ok((CoreConfig::existing_profile(std::path::Path::new(directory))?, origin.clone()))
        }
        _ => Err("Specify the extension origin and, for an isolated app, --data-dir with its exact profile".into()),
    }
}

async fn relay<
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    I: AsyncRead + Unpin + Send + 'static,
>(
    mut stream: S,
    profile: &std::path::Path,
    supported_features: Vec<String>,
    input: I,
) -> HostResult<()> {
    let challenge = read_frame(&mut stream).await?;
    if challenge.protocol_version != PROTOCOL_VERSION || challenge.sequence != 1 {
        return Err("Invalid core challenge frame".into());
    }
    let Some(wire::frame::Payload::ServerChallenge(challenge)) = challenge.payload else {
        return Err("Missing core challenge".into());
    };
    let supported_features = supported_features
        .into_iter()
        .filter(|feature| challenge.supported_features.contains(feature))
        .collect::<Vec<_>>();
    if !supported_features
        .iter()
        .any(|feature| feature == "browser_tab_opening_v2")
    {
        return Err("Sage Core does not support verified Chrome tab creation".into());
    }
    let secret = load_browser_ipc_secret(profile)?;
    let mut nonce = vec![0_u8; 32];
    getrandom::fill(&mut nonce).map_err(|_| "Randomness unavailable")?;
    let version = env!("CARGO_PKG_VERSION");
    let proof = authentication_proof_with_features(
        secret.expose(),
        &challenge.nonce,
        &nonce,
        PROTOCOL_VERSION,
        wire::ClientKind::Browser as i32,
        version,
        &supported_features,
    )?;
    write_frame(
        &mut stream,
        &frame(
            1,
            wire::frame::Payload::ClientAuthenticate(wire::ClientAuthenticate {
                client_kind: wire::ClientKind::Browser as i32,
                client_version: version.into(),
                client_nonce: nonce,
                proof: proof.to_vec(),
                supported_features: supported_features.clone(),
            }),
        ),
    )
    .await?;
    let response = read_frame(&mut stream).await?;
    if response.protocol_version != PROTOCOL_VERSION || response.sequence != 2 {
        return Err("Invalid core authentication frame".into());
    }
    let Some(wire::frame::Payload::AuthenticationResult(result)) = response.payload else {
        return Err("Core authentication rejected".into());
    };
    let expected = sage_core::ipc::server_authentication_proof_with_features(
        secret.expose(),
        &proof,
        &result.session_id,
        &result.negotiated_features,
    )?;
    if !result.accepted
        || result.negotiated_features != supported_features
        || !constant_equal(&expected, &result.server_proof)
    {
        return Err("Core identity proof rejected".into());
    }
    write_frame(
        &mut stream,
        &frame(
            2,
            wire::frame::Payload::AdapterHello(wire::AdapterHello {
                cancellation_protocol: 1,
                domain: "browser".into(),
            }),
        ),
    )
    .await?;
    relay::session(stream, input, tokio::io::stdout(), result.session_id, 2, 2).await
}

fn frame(sequence: u64, payload: wire::frame::Payload) -> wire::Frame {
    wire::Frame {
        protocol_version: PROTOCOL_VERSION,
        sequence,
        payload: Some(payload),
    }
}

fn constant_equal(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    bool::from(a.ct_eq(b))
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn native_host_authenticates_and_registers_with_the_real_core() {
        use sage_core::ipc::{IpcAuthenticator, serve};
        use sage_core::model::UnconfiguredModelProvider;
        use sage_core::secrets::{SecretBytes, install_browser_ipc_secret};
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;
        use tokio::time::{Duration, timeout};

        let temporary = tempfile::Builder::new()
            .prefix("sage-host-auth-")
            .tempdir_in("/tmp")
            .unwrap();
        let profile = temporary.path().canonicalize().unwrap();
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = CoreConfig::existing_profile(&profile).unwrap();
        let endpoint = config.ipc_endpoint.clone();
        let core = sage_core::SageCore::new(config, Arc::new(UnconfiguredModelProvider)).unwrap();
        let root = SecretBytes::new(vec![7; 32]);
        install_browser_ipc_secret(&profile, &root).unwrap();
        let server = tokio::spawn(serve(
            core.clone(),
            endpoint,
            Arc::new(IpcAuthenticator::new(root)),
        ));
        let stream = timeout(Duration::from_secs(2), async {
            loop {
                match tokio::net::UnixStream::connect(profile.join("sage-core.sock")).await {
                    Ok(stream) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tokio::task::yield_now().await;
                    }
                    Err(error) => panic!("Core listener failed: {error}"),
                }
            }
        })
        .await
        .expect("Core did not start its private listener");
        let (extension, input) = tokio::io::duplex(1024);
        let worker = tokio::spawn(async move {
            relay(
                stream,
                &profile,
                vec!["browser_tab_opening_v2".into()],
                input,
            )
            .await
        });
        let registered = timeout(Duration::from_secs(2), async {
            while !core
                .adapters
                .supports_feature("browser", "browser_tab_opening_v2")
                .await
            {
                if worker.is_finished() {
                    return false;
                }
                tokio::task::yield_now().await;
            }
            true
        })
        .await;
        drop(extension);
        let worker_result = timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
        server.abort();
        let _ = server.await;
        assert!(registered.unwrap(), "Native host failed: {worker_result:?}");
    }

    #[tokio::test]
    async fn native_host_rejects_missing_added_or_unbound_negotiated_features() {
        use sage_core::secrets::{SecretBytes, install_browser_ipc_secret};
        use tokio::time::{Duration, timeout};

        let temporary = tempfile::tempdir().unwrap();
        let root = SecretBytes::new(vec![7; 32]);
        install_browser_ipc_secret(temporary.path(), &root).unwrap();
        for (negotiated, signed) in [
            (vec![], vec![]),
            (
                vec![
                    "browser_tab_opening_v2".to_owned(),
                    "unrequested_v1".to_owned(),
                ],
                vec![
                    "browser_tab_opening_v2".to_owned(),
                    "unrequested_v1".to_owned(),
                ],
            ),
            (vec!["browser_tab_opening_v2".to_owned()], vec![]),
        ] {
            let (client, mut server) = tokio::io::duplex(8192);
            let key = sage_core::ipc::derive_browser_secret(&root);
            let server = tokio::spawn(async move {
                write_frame(
                    &mut server,
                    &frame(
                        1,
                        wire::frame::Payload::ServerChallenge(wire::ServerChallenge {
                            nonce: vec![1; 32],
                            supported_features: vec!["browser_tab_opening_v2".into()],
                            ..Default::default()
                        }),
                    ),
                )
                .await
                .unwrap();
                let Some(wire::frame::Payload::ClientAuthenticate(client)) =
                    read_frame(&mut server).await.unwrap().payload
                else {
                    panic!("Missing authentication");
                };
                let proof = sage_core::ipc::server_authentication_proof_with_features(
                    key.expose(),
                    &client.proof,
                    "test-session",
                    &signed,
                )
                .unwrap();
                write_frame(
                    &mut server,
                    &frame(
                        2,
                        wire::frame::Payload::AuthenticationResult(wire::AuthenticationResult {
                            accepted: true,
                            session_id: "test-session".into(),
                            server_proof: proof.to_vec(),
                            negotiated_features: negotiated,
                            ..Default::default()
                        }),
                    ),
                )
                .await
                .unwrap();
                assert!(
                    read_frame(&mut server).await.is_err(),
                    "Untrusted negotiation admitted an adapter"
                );
            });
            let (_extension, input) = tokio::io::duplex(1024);
            let result = timeout(
                Duration::from_secs(2),
                relay(
                    client,
                    temporary.path(),
                    vec!["browser_tab_opening_v2".into()],
                    input,
                ),
            )
            .await
            .unwrap();
            assert_eq!(
                result.unwrap_err().to_string(),
                "Core identity proof rejected"
            );
            timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn browser_support_is_negotiated_from_the_extension_hello() {
        use tokio::io::AsyncWriteExt;

        for features in [
            vec!["browser_tab_opening_v2"],
            vec![sage_core::browser_download::FEATURE, "browser_tab_opening_v2"],
            vec![sage_core::browser_download::HISTORY_FEATURE, sage_core::browser_download::FEATURE, "browser_tab_opening_v2"],
            vec![
                sage_core::browser_download::HISTORY_FEATURE,
                sage_core::browser_download::FILTER_FEATURE,
                sage_core::browser_download::FEATURE,
                "browser_tab_opening_v2",
            ],
            vec![
                sage_core::browser_download::HISTORY_FEATURE,
                sage_core::browser_download::FILTER_FEATURE,
                sage_core::browser_download::FEATURE,
                sage_core::browser_form::FEATURE,
                "browser_tab_opening_v2",
            ],
            vec![
                sage_core::browser_download::HISTORY_FEATURE,
                sage_core::browser_download::FILTER_FEATURE,
                sage_core::browser_download::FEATURE,
                sage_core::browser_form::FEATURE,
                sage_core::workspace_capture::BROWSER_FEATURE,
                "browser_tab_opening_v2",
            ],
        ] {
            let mut hello = tokio::io::duplex(1024);
            let payload = serde_json::json!({
                "type":"sage_browser_companion_hello", "protocol_version":1,
                "supported_features":features,
            });
            let bytes = serde_json::to_vec(&payload).unwrap();
            hello.0.write_u32_le(bytes.len() as u32).await.unwrap();
            hello.0.write_all(&bytes).await.unwrap();
            assert_eq!(read_extension_hello(&mut hello.1).await.unwrap(), features);
        }
    }

    #[tokio::test]
    async fn stale_or_overbroad_extension_hello_does_not_advertise_browser_support() {
        use tokio::io::AsyncWriteExt;

        for payload in [
            serde_json::json!({"type":"old_extension","protocol_version":1,"supported_features":["browser_tab_opening_v2"]}),
            serde_json::json!({"type":"sage_browser_companion_hello","protocol_version":0,"supported_features":["browser_tab_opening_v2"]}),
            serde_json::json!({"type":"sage_browser_companion_hello","protocol_version":1,"supported_features":[]}),
            serde_json::json!({"type":"sage_browser_companion_hello","protocol_version":1,"supported_features":["browser_tab_opening_v2","arbitrary_page_access"]}),
            serde_json::json!({"type":"sage_browser_companion_hello","protocol_version":1,"supported_features":[sage_core::browser_download::FILTER_FEATURE,"browser_tab_opening_v2"]}),
        ] {
            let mut stream = tokio::io::duplex(1024);
            let bytes = serde_json::to_vec(&payload).unwrap();
            stream.0.write_u32_le(bytes.len() as u32).await.unwrap();
            stream.0.write_all(&bytes).await.unwrap();
            assert!(read_extension_hello(&mut stream.1).await.is_err());
        }
    }

    #[test]
    fn an_explicit_profile_routes_every_resource_to_that_profile_and_never_redirects() {
        let root = std::env::temp_dir().join(format!("sage-host-profile-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let origin = format!("chrome-extension://{}/", "a".repeat(32));
        let (configuration, selected_origin) = host_configuration(vec![
            "--data-dir".into(),
            root.to_string_lossy().into_owned(),
            origin.clone(),
        ])
        .unwrap();
        assert_eq!(selected_origin, origin);
        assert_eq!(configuration.data_dir, root);
        assert_eq!(configuration.database_path, root.join("local-state.db"));
        assert_eq!(configuration.recovery_dir, root.join("local-recovery"));
        assert_eq!(configuration.maximum_replans, 0);
        let IpcEndpoint::UnixSocket(socket) = configuration.ipc_endpoint;
        assert_eq!(socket, root.join("sage-core.sock"));
        for invalid in ["relative", "/nonexistent-sage-profile"] {
            assert!(
                host_configuration(vec!["--data-dir".into(), invalid.into(), origin.clone()])
                    .is_err()
            );
        }
        assert!(host_configuration(vec!["--data-dir".into(), origin]).is_err());
        std::fs::remove_dir(root).unwrap();
    }
}
