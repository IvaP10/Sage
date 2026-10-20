use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sage_core::config::{CoreConfig, IpcEndpoint};
use sage_core::file_secret_store::FileSecretStore;
use sage_core::ipc::{IpcAuthenticator, serve};
use sage_core::model::{ModelProvider, UnconfiguredModelProvider};
use sage_core::openai_provider::OpenAIResponsesProvider;
use sage_core::secrets::{SecretBytes, SecretStore, load_or_create_ipc_secret};
use sage_core::{CoreError, CoreResult, SageCore};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("sage_core=info")),
        )
        .with_target(false)
        .init();

    let mut config = CoreConfig::platform_default()?;
    let launch = apply_arguments(&mut config)?;
    if launch.development_profile {
        #[cfg(debug_assertions)]
        sage_core::development_profile::validate(&config.data_dir)?;
        #[cfg(not(debug_assertions))]
        return Err(CoreError::InvalidAction(
            "Development profiles require a development build".into(),
        )
        .into());
    }
    let secret_store: Arc<dyn SecretStore> = Arc::new(FileSecretStore::open(&config.data_dir)?);
    let secret = if launch.bootstrap_stdin {
        read_bootstrap_secret()?
    } else {
        load_or_create_ipc_secret(Arc::clone(&secret_store))?
    };
    sage_core::secrets::install_browser_ipc_secret(&config.data_dir, &secret)?;
    let authenticator = Arc::new(IpcAuthenticator::new(secret));
    // The product uses the explicitly selected HTTP model connection. Candidate
    // runtime evaluation remains opt-in; starting a health-only helper must not
    // imply that a bundled model is available or consume resources at startup.
    // Hosted inference is opt-in with exact per-turn data-release approval.
    // Exact loopback accepts a keyless on-device endpoint. An absent connection
    // stays unconfigured; it never starts or selects another model.
    let model: Arc<dyn ModelProvider> = match OpenAIResponsesProvider::from_environment()? {
        Some(provider) => {
            tracing::info!(
                local = provider.descriptor().local,
                "explicit model endpoint configured"
            );
            Arc::new(provider)
        }
        None => Arc::new(UnconfiguredModelProvider),
    };
    let core = SageCore::new_with_secret_store(config.clone(), model, secret_store)?;
    core.start_scheduler();
    serve(core, config.ipc_endpoint, authenticator).await?;
    Ok(())
}

#[derive(Debug, Default)]
struct LaunchOptions {
    bootstrap_stdin: bool,
    development_profile: bool,
}

fn apply_arguments(config: &mut CoreConfig) -> CoreResult<LaunchOptions> {
    parse_arguments(config, std::env::args_os().skip(1))
}

fn parse_arguments(
    config: &mut CoreConfig,
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
) -> CoreResult<LaunchOptions> {
    let mut launch = LaunchOptions::default();
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--data-dir") => {
                let value = arguments
                    .next()
                    .ok_or_else(|| CoreError::InvalidAction("--data-dir requires a path".into()))?;
                let path = PathBuf::from(value);
                if !path.is_absolute() {
                    return Err(CoreError::InvalidAction(
                        "--data-dir must be an absolute path".into(),
                    ));
                }
                config.data_dir = path.clone();
                config.database_path = path.join("local-state.db");
                config.recovery_dir = path.join("local-recovery");
                #[cfg(unix)]
                {
                    config.ipc_endpoint = IpcEndpoint::UnixSocket(path.join("sage-core.sock"));
                }
            }
            #[cfg(unix)]
            Some("--socket") => {
                let value = arguments
                    .next()
                    .ok_or_else(|| CoreError::InvalidAction("--socket requires a path".into()))?;
                let path = PathBuf::from(value);
                if !path.is_absolute() {
                    return Err(CoreError::InvalidAction(
                        "--socket must be an absolute path".into(),
                    ));
                }
                config.ipc_endpoint = IpcEndpoint::UnixSocket(path);
            }
            Some("--version") => {
                println!("sage-core {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            Some("--bootstrap-stdin") => {
                launch.bootstrap_stdin = true;
            }
            Some("--development-profile") if cfg!(debug_assertions) => {
                launch.development_profile = true;
            }
            _ => {
                return Err(CoreError::InvalidAction(format!(
                    "unknown argument: {}",
                    argument.to_string_lossy()
                )));
            }
        }
    }
    Ok(launch)
}

fn read_bootstrap_secret() -> CoreResult<SecretBytes> {
    use std::io::{BufRead, Read};

    let mut encoded = String::new();
    std::io::stdin()
        .lock()
        .take(256)
        .read_line(&mut encoded)
        .map_err(CoreError::Io)?;
    let bytes = STANDARD
        .decode(encoded.trim())
        .map_err(|_| CoreError::AuthenticationFailed)?;
    if bytes.len() != 32 {
        return Err(CoreError::AuthenticationFailed);
    }
    Ok(SecretBytes::new(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn development_profile_requires_an_explicit_flag() {
        let mut config = CoreConfig::platform_default().unwrap();
        let root = tempfile::tempdir().unwrap();
        let arguments = [
            std::ffi::OsString::from("--data-dir"),
            root.path().as_os_str().into(),
        ];
        let ordinary = parse_arguments(&mut config, arguments.clone()).unwrap();
        assert!(!ordinary.development_profile);
        assert!(!ordinary.bootstrap_stdin);
        assert_eq!(config.data_dir, root.path());
        let development = parse_arguments(
            &mut config,
            arguments
                .into_iter()
                .chain(["--bootstrap-stdin".into(), "--development-profile".into()]),
        );
        if cfg!(debug_assertions) {
            let development = development.unwrap();
            assert!(development.development_profile);
            assert!(development.bootstrap_stdin);
        } else {
            assert!(development.is_err());
        }
    }

    #[test]
    fn argument_errors_do_not_fall_back_to_default_paths() {
        let mut config = CoreConfig::platform_default().unwrap();
        for arguments in [
            vec!["--data-dir"],
            vec!["--data-dir", "relative"],
            vec!["--unknown"],
        ] {
            assert!(parse_arguments(&mut config, arguments.into_iter().map(Into::into)).is_err());
        }
    }
}
