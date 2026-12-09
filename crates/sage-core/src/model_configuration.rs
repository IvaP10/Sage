//! Explicit saved model connections. Keys stay in private local storage;
//! metadata and pending key cleanup stay in the encrypted local database.
use std::future::Future;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OnceCell, watch};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use crate::generation_queue::{GenerationPermit, GenerationQueue, Priority};
use crate::model::{
    ModelProvider, ModelRole, ModelTurn, ProviderDescriptor, TurnContext, UnconfiguredModelProvider,
};
use crate::openai_provider::OpenAIResponsesProvider;
use crate::secrets::{SecretBytes, SecretStore};
use crate::storage::LocalStore;
use crate::{CoreError, CoreResult};

const MAX_CONNECTIONS: usize = 8;
const MAX_STATE_BYTES: usize = 32 * 1024;
const MAX_CLEANUP: i64 = 64;
const KEY_PREFIX: &str = "model-connection-v1/";
const MAX_CREDENTIAL_BYTES: usize = 8 * 1024;
const CONFIGURATION_RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) async fn pin_local_reasoning(
    models: Option<&ModelConfiguration>,
    purpose: &str,
) -> CoreResult<ModelLease> {
    let error = || CoreError::Model(format!("Choose a local reasoning model to {purpose}."));
    let lease = models.ok_or_else(error)?.pin().await?;
    let descriptor = lease.provider.descriptor();
    if !descriptor.local
        || descriptor.id == "unconfigured"
        || !descriptor.roles.contains(&ModelRole::Reasoning)
        || lease.provider.data_destination()?.is_some()
    {
        return Err(error());
    }
    Ok(lease)
}

#[derive(Serialize)]
struct CredentialToStore<'a> {
    version: u32,
    connection_id: Uuid,
    endpoint: &'a str,
    api_key: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCredential {
    version: u32,
    connection_id: Uuid,
    endpoint: String,
    api_key: String,
}

impl Drop for StoredCredential {
    fn drop(&mut self) {
        self.api_key.zeroize();
    }
}

fn provider_from_credential(
    connection: &SavedConnection,
    secret: &SecretBytes,
) -> CoreResult<Arc<dyn ModelProvider>> {
    let invalid_key =
        || CoreError::SecretStore("The saved model key does not match this connection".into());
    if secret.expose().len() > MAX_CREDENTIAL_BYTES {
        return Err(invalid_key());
    }
    let credential: StoredCredential =
        serde_json::from_slice(secret.expose()).map_err(|_| invalid_key())?;
    let endpoint =
        OpenAIResponsesProvider::validate_configuration(&connection.model, &connection.base_url)?;
    if credential.version != 1
        || credential.connection_id != connection.id
        || credential.endpoint != endpoint
    {
        return Err(invalid_key());
    }
    OpenAIResponsesProvider::configured(
        SecretBytes::new(credential.api_key.as_bytes().to_vec()),
        connection.model.clone(),
        &connection.base_url,
    )
    .map(|provider| Arc::new(provider) as Arc<dyn ModelProvider>)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Selection {
    #[default]
    Startup,
    Disabled,
    NativePackage,
    Connection {
        id: Uuid,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedConnection {
    id: Uuid,
    name: String,
    model: String,
    base_url: String,
    account: String,
    removing: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedState {
    revision: u64,
    selection: Selection,
    connections: Vec<SavedConnection>,
    #[serde(default)]
    cloud_models_disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_package: Option<SavedNativePackage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedNativePackage {
    directory: std::path::PathBuf,
    manifest_sha256: String,
    #[serde(default)]
    vision: bool,
}

#[cfg(all(target_os = "macos", feature = "qwen35-worker-generate"))]
impl SavedNativePackage {
    fn provider(
        &self,
        worker: Option<crate::inference_worker_process::LoadedQwen35CandidateWorker>,
    ) -> Arc<dyn ModelProvider> {
        Arc::new(
            crate::inference_worker_provider::IsolatedQwen35WorkerProvider::saved(
                self.directory.clone(),
                self.manifest_sha256.clone(),
                worker,
                self.vision,
            ),
        )
    }
}

fn native_import_available() -> bool {
    #[cfg(all(target_os = "macos", feature = "qwen35-worker-generate"))]
    return sage_model_package::application_trusted_qwen35_package_keys()
        .is_ok_and(|keys| !keys.is_empty());
    #[cfg(not(all(target_os = "macos", feature = "qwen35-worker-generate")))]
    false
}

#[derive(Clone, Debug)]
pub struct ConnectionView {
    pub id: Uuid,
    pub name: String,
    pub model: String,
    pub endpoint: String,
    pub base_url: String,
    pub removing: bool,
}

#[derive(Clone, Debug)]
pub struct ConfigurationView {
    pub locked: bool,
    pub revision: u64,
    pub selection: Selection,
    pub startup: ProviderDescriptor,
    pub connections: Vec<ConnectionView>,
    pub pending_cleanup: u32,
    pub cloud_models_disabled: bool,
    pub native_package_saved: bool,
    pub native_import_available: bool,
}

/// Never derive Debug/Serialize for credential-bearing input.
pub struct SaveConnection {
    pub id: Uuid,
    pub expected_revision: u64,
    pub name: String,
    pub model: String,
    pub base_url: String,
    pub api_key: Zeroizing<String>,
    pub select: bool,
}

struct Binding {
    saved: Option<SavedConnection>,
    provider: OnceCell<Result<Arc<dyn ModelProvider>, ()>>,
    loading: Arc<Mutex<()>>,
}

impl Binding {
    fn fixed(provider: Arc<dyn ModelProvider>) -> Arc<Self> {
        Arc::new(Self {
            saved: None,
            provider: OnceCell::new_with(Some(Ok(provider))),
            loading: Arc::default(),
        })
    }

    fn saved(connection: SavedConnection) -> Arc<Self> {
        Arc::new(Self {
            saved: Some(connection),
            provider: OnceCell::new(),
            loading: Arc::default(),
        })
    }

    async fn resolve(
        self: &Arc<Self>,
        secrets: Arc<dyn SecretStore>,
        vault_lane: Arc<Mutex<()>>,
        generation: Uuid,
        changes: watch::Receiver<Uuid>,
    ) -> CoreResult<Arc<dyn ModelProvider>> {
        if let Some(result) = self.provider.get() {
            return loaded(result);
        }
        let binding = self.clone();
        // The accepted job retains its lane even when the task/UI disconnects.
        // Cancellation cannot create a second concurrent OS credential prompt.
        tokio::spawn(async move {
            let _guard = binding.loading.clone().lock_owned().await;
            if let Some(result) = binding.provider.get() {
                return loaded(result);
            }
            let _vault_guard = vault_lane.lock_owned().await;
            if *changes.borrow() != generation {
                return Err(model_changed());
            }
            let connection = binding
                .saved
                .as_ref()
                .expect("fixed bindings are initialized")
                .clone();
            let account = connection.account.clone();
            let key = tokio::task::spawn_blocking(move || secrets.get(&account)).await;
            let result = match key {
                Ok(Ok(Some(key))) => provider_from_credential(&connection, &key).map_err(|_| ()),
                _ => Err(()),
            };
            let _ = binding.provider.set(result);
            loaded(binding.provider.get().expect("model load settled"))
        })
        .await
        .map_err(|_| CoreError::SecretStore("Model credential job exited".into()))?
    }
}

fn loaded(result: &Result<Arc<dyn ModelProvider>, ()>) -> CoreResult<Arc<dyn ModelProvider>> {
    result.as_ref().cloned().map_err(|_| {
        CoreError::SecretStore(
            "This model's saved key is unavailable. Reconnect it in Settings.".into(),
        )
    })
}

struct RuntimeState {
    saved: SavedState,
    binding: Arc<Binding>,
    restored: bool,
    configuration_error: bool,
}

pub struct ModelConfiguration {
    store: LocalStore,
    secrets: Arc<dyn SecretStore>,
    startup: Arc<dyn ModelProvider>,
    runtime: RwLock<RuntimeState>,
    changes: watch::Sender<Uuid>,
    lane: Arc<Mutex<()>>,
    vault_lane: Arc<Mutex<()>>,
    generation_queue: Arc<GenerationQueue>,
}

pub struct ModelLease {
    pub provider: Arc<dyn ModelProvider>,
    generation: Uuid,
    changes: watch::Receiver<Uuid>,
    generation_queue: Arc<GenerationQueue>,
}

impl ModelLease {
    pub fn ensure_current(&self) -> CoreResult<()> {
        if *self.changes.borrow() != self.generation {
            return Err(model_changed());
        }
        Ok(())
    }

    pub async fn revoked(&self) {
        wait_for_model_change(self.generation, self.changes.clone()).await;
    }

    pub(crate) async fn reserve_generation(
        &self,
        priority: Priority,
        deadline: Instant,
    ) -> CoreResult<Option<GenerationPermit<'_>>> {
        self.ensure_current()?;
        let descriptor = self.provider.descriptor();
        if !descriptor.local
            || descriptor.id == "unconfigured"
            || self.provider.data_destination()?.is_some()
        {
            return Ok(None);
        }
        let permit = tokio::select! {
            biased;
            _ = self.revoked() => return Err(model_changed()),
            result = timeout_at(deadline, self.generation_queue.acquire(priority)) => {
                result.map_err(|_| queue_timeout())??
            }
        };
        self.ensure_current()?;
        if Instant::now() >= deadline {
            return Err(queue_timeout());
        }
        Ok(Some(permit))
    }

    pub(crate) async fn next_local_turn(
        &self,
        context: TurnContext,
        priority: Priority,
        deadline: Instant,
        generation_budget: Duration,
    ) -> CoreResult<ModelTurn> {
        // Internal scoped analysis is allowed only on the selected local route.
        if !self.provider.descriptor().local || self.provider.data_destination()?.is_some() {
            return Err(CoreError::Model(
                "This analysis requires a local model.".into(),
            ));
        }
        let _permit = self.reserve_generation(priority, deadline).await?;
        let bounded_deadline = deadline.min(Instant::now() + generation_budget);
        let response = tokio::select! {
            biased;
            _ = self.revoked() => return Err(model_changed()),
            result = timeout_at(bounded_deadline, self.provider.next_turn(context)) =>
                result.map_err(|_| CoreError::Timeout("The local model turn exceeded its time limit.".into()))??,
        };
        self.ensure_current()?;
        Ok(response)
    }
}

fn queue_timeout() -> CoreError {
    CoreError::Timeout("The local model request expired while waiting for a turn.".into())
}

async fn wait_for_model_change(generation: Uuid, mut changes: watch::Receiver<Uuid>) {
    loop {
        if *changes.borrow_and_update() != generation {
            return;
        }
        if changes.changed().await.is_err() {
            return;
        }
    }
}

pub fn model_changed() -> CoreError {
    CoreError::Model(
        "The model connection changed. Send a new request to review its destination.".into(),
    )
}

impl ModelConfiguration {
    pub fn new(
        store: LocalStore,
        secrets: Arc<dyn SecretStore>,
        startup: Arc<dyn ModelProvider>,
    ) -> CoreResult<Arc<Self>> {
        store.migrate_model_configuration()?;
        let (changes, _) = watch::channel(Uuid::new_v4());
        let models = Arc::new(Self {
            store,
            secrets,
            startup: startup.clone(),
            runtime: RwLock::new(RuntimeState {
                saved: SavedState::default(),
                binding: Binding::fixed(startup),
                restored: false,
                configuration_error: false,
            }),
            changes,
            lane: Arc::default(),
            vault_lane: Arc::default(),
            generation_queue: Arc::default(),
        });
        if !models.store.is_locked() {
            let _ = models.restore();
        }
        Ok(models)
    }

    pub fn restore(&self) -> CoreResult<()> {
        if self.store.is_locked() {
            return Err(CoreError::PermissionRequired(
                "Open saved history before loading model connections".into(),
            ));
        }
        let state = match self.store.with_connection(|db| Ok(read_state(db)?)) {
            Ok(state) => state,
            Err(error) => {
                let mut runtime = self.runtime.write().expect("model state poisoned");
                runtime.configuration_error = true;
                runtime.binding = Binding::fixed(Arc::new(UnconfiguredModelProvider));
                self.changes.send_replace(Uuid::new_v4());
                return Err(error);
            }
        };
        self.install(state, false);
        Ok(())
    }

    fn install(&self, state: SavedState, force: bool) {
        self.install_with_native(state, force, None);
    }

    fn install_with_native(
        &self,
        state: SavedState,
        force: bool,
        prepared_native: Option<Arc<dyn ModelProvider>>,
    ) {
        let mut runtime = self.runtime.write().expect("model state poisoned");
        let changed = force
            || runtime.configuration_error
            || !runtime.restored
            || !same_binding(&runtime.saved, &state);
        if changed {
            runtime.binding = match &state.selection {
                Selection::Startup => Binding::fixed(self.startup.clone()),
                Selection::Disabled => Binding::fixed(Arc::new(UnconfiguredModelProvider)),
                Selection::NativePackage => {
                    #[cfg(all(target_os = "macos", feature = "qwen35-worker-generate"))]
                    let prepared_native = prepared_native.or_else(|| {
                        state
                            .native_package
                            .as_ref()
                            .map(|package| package.provider(None))
                    });
                    Binding::fixed(
                        prepared_native.unwrap_or_else(|| Arc::new(UnconfiguredModelProvider)),
                    )
                }
                Selection::Connection { id } => Binding::saved(
                    state
                        .connections
                        .iter()
                        .find(|profile| profile.id == *id && !profile.removing)
                        .expect("validated selection")
                        .clone(),
                ),
            };
            self.changes.send_replace(Uuid::new_v4());
        }
        runtime.saved = state;
        runtime.restored = true;
        runtime.configuration_error = false;
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        let runtime = self.runtime.read().expect("model state poisoned");
        if let Some(connection) = &runtime.binding.saved {
            ProviderDescriptor {
                id: format!("saved-responses:{}", connection.id),
                display_name: runtime
                    .saved
                    .connections
                    .iter()
                    .find(|profile| profile.id == connection.id)
                    .map(|profile| profile.name.clone())
                    .unwrap_or_else(|| connection.name.clone()),
                local: false,
                roles: vec![crate::model::ModelRole::Reasoning],
            }
        } else {
            runtime
                .binding
                .provider
                .get()
                .and_then(|value| value.as_ref().ok())
                .expect("fixed model initialized")
                .descriptor()
        }
    }

    pub async fn pin(&self) -> CoreResult<ModelLease> {
        let (binding, generation, changes, cloud_models_disabled) = {
            let runtime = self.runtime.read().expect("model state poisoned");
            if runtime.configuration_error || !runtime.restored {
                return Err(CoreError::Model("Saved model settings are unavailable. Review them in Settings before using a model.".into()));
            }
            (
                runtime.binding.clone(),
                *self.changes.borrow(),
                self.changes.subscribe(),
                runtime.saved.cloud_models_disabled,
            )
        };
        let provider = tokio::select! {
            biased;
            _ = wait_for_model_change(generation, changes.clone()) => return Err(model_changed()),
            result = binding.resolve(self.secrets.clone(), self.vault_lane.clone(), generation, changes.clone()) => result?,
        };
        let lease = ModelLease {
            provider,
            generation,
            changes,
            generation_queue: self.generation_queue.clone(),
        };
        lease.ensure_current()?;
        if cloud_models_disabled
            && (!lease.provider.descriptor().local || lease.provider.data_destination()?.is_some())
        {
            return Err(CoreError::Model(
                "Cloud inference is off. Select a local model in Settings.".into(),
            ));
        }
        Ok(lease)
    }

    #[cfg(test)]
    pub(crate) fn waiting_generations(&self, priority: Priority) -> usize {
        self.generation_queue.waiting(priority)
    }

    pub fn view(&self) -> CoreResult<ConfigurationView> {
        let runtime = self.runtime.read().expect("model state poisoned");
        if runtime.configuration_error {
            return Err(CoreError::Storage(
                "Saved model settings could not be loaded. Other local tasks remain available."
                    .into(),
            ));
        }
        let locked = self.store.is_locked();
        let state = &runtime.saved;
        Ok(ConfigurationView {
            locked,
            revision: state.revision,
            selection: state.selection.clone(),
            cloud_models_disabled: state.cloud_models_disabled,
            native_package_saved: state.native_package.is_some(),
            native_import_available: native_import_available(),
            startup: self.startup.descriptor(),
            connections: state
                .connections
                .iter()
                .map(|profile| {
                    Ok(ConnectionView {
                        id: profile.id,
                        name: profile.name.clone(),
                        model: profile.model.clone(),
                        endpoint: OpenAIResponsesProvider::validate_configuration(
                            &profile.model,
                            &profile.base_url,
                        )?,
                        base_url: profile.base_url.clone(),
                        removing: profile.removing,
                    })
                })
                .collect::<CoreResult<_>>()?,
            pending_cleanup: if locked {
                0
            } else {
                self.store.with_connection(|db| {
                    Ok(db.query_row(
                        "SELECT COUNT(*) FROM model_credential_cleanup",
                        [],
                        |row| row.get(0),
                    )?)
                })?
            },
        })
    }

    /// Metadata readback for broker tools. No credential is loaded or tested.
    pub(crate) fn durable_view(&self) -> CoreResult<ConfigurationView> {
        let view = self.view()?;
        if view.locked {
            return Err(CoreError::PermissionRequired(
                "Open saved history before reading model settings".into(),
            ));
        }
        let persisted = self.store.with_connection(|db| Ok(read_state(db)?))?;
        let runtime = self.runtime.read().expect("model state poisoned");
        if persisted != runtime.saved || persisted.revision != view.revision {
            return Err(invalid(
                "Model settings changed during readback. Refresh before continuing.",
            ));
        }
        Ok(view)
    }

    pub async fn save(self: &Arc<Self>, input: SaveConnection) -> CoreResult<ConfigurationView> {
        self.run_update(CONFIGURATION_RESPONSE_TIMEOUT, move |models| async move {
            models.save_owned(input).await
        })
        .await
    }

    async fn run_update<F, Fut>(
        self: &Arc<Self>,
        deadline: std::time::Duration,
        operation: F,
    ) -> CoreResult<ConfigurationView>
    where
        F: FnOnce(Arc<Self>) -> Fut + Send + 'static,
        Fut: Future<Output = CoreResult<ConfigurationView>> + Send + 'static,
    {
        // At most one accepted update exists. A timed-out caller must not
        // accumulate credential jobs behind an OS request that is still live.
        let guard = self.lane.clone().try_lock_owned().map_err(|_| {
            CoreError::Busy(
                "A model settings change is still finishing. Refresh after it completes.".into(),
            )
        })?;
        let models = self.clone();
        let job = tokio::spawn(async move {
            let _guard = guard;
            operation(models).await
        });
        tokio::time::timeout(deadline, job).await.map_err(|_| {
            CoreError::Timeout("Local storage is still handling this change. It can finish in the background; refresh settings before retrying.".into())
        })?.map_err(|_| CoreError::Storage("Model settings job exited".into()))?
    }

    async fn save_owned(&self, input: SaveConnection) -> CoreResult<ConfigurationView> {
        let mut state = self.require_revision(input.expected_revision)?;
        validate_name(&input.name)?;
        if input.id.is_nil() {
            return Err(invalid("A model connection needs a fresh identity"));
        }
        let endpoint =
            OpenAIResponsesProvider::validate_configuration(&input.model, &input.base_url)?;
        let old = state
            .connections
            .iter()
            .find(|profile| profile.id == input.id)
            .cloned();
        if old.as_ref().is_some_and(|profile| profile.removing) {
            return Err(invalid("Finish removing this connection first"));
        }
        if old.is_none() && state.connections.len() >= MAX_CONNECTIONS {
            return Err(invalid("At most eight model connections can be saved"));
        }
        let loopback = crate::network::exact_loopback(
            &url::Url::parse(&endpoint).map_err(|_| invalid("The model endpoint is invalid"))?,
        );
        let endpoint_changed = old.as_ref().is_some_and(|old| {
            OpenAIResponsesProvider::validate_configuration(&old.model, &old.base_url)
                .is_ok_and(|previous| previous != endpoint)
        });
        // An unauthenticated loopback server still gets an endpoint-bound
        // credential envelope. A URL change never carries a prior server's key.
        let new_key =
            !input.api_key.is_empty() || (loopback && (old.is_none() || endpoint_changed));
        let account = if new_key {
            format!("{KEY_PREFIX}{}/{}", input.id, Uuid::new_v4())
        } else {
            let old = old
                .as_ref()
                .ok_or_else(|| invalid("Enter the API key for this connection"))?;
            if OpenAIResponsesProvider::validate_configuration(&old.model, &old.base_url)?
                != endpoint
            {
                return Err(invalid(
                    "Enter the API key again when changing the service URL",
                ));
            }
            old.account.clone()
        };
        // Fully validate new credentials before touching durable state or credential files.
        let prepared = if new_key {
            Some(Arc::new(OpenAIResponsesProvider::configured(
                SecretBytes::new(input.api_key.as_bytes().to_vec()),
                input.model.clone(),
                &input.base_url,
            )?) as Arc<dyn ModelProvider>)
        } else {
            None
        };
        if new_key {
            self.store.with_connection(|db| {
                stage_cleanup(db, &account)?;
                Ok(())
            })?;
            let secrets = self.secrets.clone();
            let staged = account.clone();
            let encoded = serde_json::to_vec(&CredentialToStore {
                version: 1,
                connection_id: input.id,
                endpoint: &endpoint,
                api_key: &input.api_key,
            })?;
            let key = SecretBytes::new(encoded);
            let vault_guard = self.vault_lane.clone().lock_owned().await;
            let saved = tokio::task::spawn_blocking(move || secrets.set(&staged, &key)).await;
            drop(vault_guard);
            if !matches!(saved, Ok(Ok(()))) {
                self.cleanup().await?;
                return Err(CoreError::SecretStore("The model key could not be saved in local storage; the current connection is unchanged".into()));
            }
        }
        let connection = SavedConnection {
            id: input.id,
            name: input.name,
            model: input.model,
            base_url: input.base_url,
            account: account.clone(),
            removing: false,
        };
        state
            .connections
            .retain(|profile| profile.id != connection.id);
        state.connections.push(connection);
        if input.select {
            state.selection = Selection::Connection { id: input.id };
        } else if state.selection == (Selection::Connection { id: input.id }) {
            state.selection = Selection::Disabled;
        }
        let previous_account = old
            .filter(|old| old.account != account)
            .map(|old| old.account);
        self.commit(&mut state, input.expected_revision, |db| {
            if new_key {
                db.execute(
                    "DELETE FROM model_credential_cleanup WHERE account=?1",
                    [&account],
                )?;
            }
            if let Some(old) = &previous_account {
                stage_cleanup(db, old)?;
            }
            Ok(())
        })?;
        self.install(state, false);
        if let Some(provider) = prepared {
            let runtime = self.runtime.read().expect("model state poisoned");
            if runtime
                .binding
                .saved
                .as_ref()
                .is_some_and(|profile| profile.id == input.id && profile.account == account)
            {
                let _ = runtime.binding.provider.set(Ok(provider));
            }
        }
        self.cleanup().await?;
        self.view()
    }

    pub async fn select(
        self: &Arc<Self>,
        selection: Selection,
        expected_revision: u64,
    ) -> CoreResult<ConfigurationView> {
        self.run_update(CONFIGURATION_RESPONSE_TIMEOUT, move |models| async move {
            models.select_owned(selection, expected_revision)
        })
        .await
    }

    #[cfg(all(target_os = "macos", feature = "qwen35-worker-generate"))]
    pub async fn import_native_package(
        self: &Arc<Self>,
        directory: std::path::PathBuf,
        expected_revision: u64,
    ) -> CoreResult<ConfigurationView> {
        if !valid_native_path(&directory) || !native_import_available() {
            return Err(invalid(
                "Choose a signed local model package supported by this Sage build",
            ));
        }
        self.run_update(Duration::from_secs(120), move |models| async move {
            let mut state = models.require_revision(expected_revision)?;
            let worker = tokio::time::timeout(
                Duration::from_secs(110),
                crate::inference_worker_process::load_signed_qwen35_package_directory(
                    directory.clone(),
                    None,
                ),
            )
            .await
            .map_err(|_| {
                CoreError::Timeout("The local model did not load within its time limit".into())
            })?
            .map_err(|error| {
                CoreError::Model(format!(
                    "Sage could not load the signed local model. {error:#}"
                ))
            })?;
            let package = SavedNativePackage {
                directory,
                manifest_sha256: worker.load_receipt().manifest_sha256.clone(),
                vision: worker.supports_visual_evidence(),
            };
            let provider = package.provider(Some(worker));
            state.native_package = Some(package);
            state.selection = Selection::NativePackage;
            models.commit(&mut state, expected_revision, |_| Ok(()))?;
            models.install_with_native(state, true, Some(provider));
            models.view()
        })
        .await
    }

    pub async fn forget_native_package(
        self: &Arc<Self>,
        expected_revision: u64,
    ) -> CoreResult<ConfigurationView> {
        self.run_update(CONFIGURATION_RESPONSE_TIMEOUT, move |models| async move {
            let mut state = models.require_revision(expected_revision)?;
            state.native_package = None;
            if state.selection == Selection::NativePackage {
                state.selection = Selection::Disabled;
            }
            models.commit(&mut state, expected_revision, |_| Ok(()))?;
            models.install(state, false);
            models.view()
        })
        .await
    }

    fn select_owned(
        &self,
        selection: Selection,
        expected_revision: u64,
    ) -> CoreResult<ConfigurationView> {
        let mut state = self.require_revision(expected_revision)?;
        state.selection = selection;
        validate_state(&state)?;
        self.commit(&mut state, expected_revision, |_| Ok(()))?;
        self.install(state, true);
        self.view()
    }

    /// Unlike credential updates, a selection needs no asynchronous OS work.
    /// Complete it under the same lane without creating a detached mutation
    /// that could commit after its task has been cancelled.
    pub(crate) fn select_for_action(
        &self,
        selection: Selection,
        expected_revision: u64,
    ) -> CoreResult<ConfigurationView> {
        let _guard = self.lane.try_lock().map_err(|_| {
            CoreError::Busy(
                "A model settings change is still finishing. Refresh after it completes.".into(),
            )
        })?;
        self.select_owned(selection, expected_revision)
    }

    pub(crate) fn set_cloud_models_disabled(
        &self,
        disabled: bool,
        expected_revision: u64,
    ) -> CoreResult<ConfigurationView> {
        let _guard = self.lane.try_lock().map_err(|_| {
            CoreError::Busy(
                "A model settings change is still finishing. Refresh after it completes.".into(),
            )
        })?;
        let mut state = self.require_revision(expected_revision)?;
        if state.cloud_models_disabled != disabled {
            state.cloud_models_disabled = disabled;
            self.commit(&mut state, expected_revision, |_| Ok(()))?;
            self.install(state, false);
        }
        self.durable_view()
    }

    pub async fn remove(
        self: &Arc<Self>,
        id: Uuid,
        expected_revision: u64,
    ) -> CoreResult<ConfigurationView> {
        self.run_update(CONFIGURATION_RESPONSE_TIMEOUT, move |models| async move {
            let mut state = models.require_revision(expected_revision)?;
            let profile = state
                .connections
                .iter_mut()
                .find(|profile| profile.id == id)
                .ok_or_else(|| invalid("This connection no longer exists"))?;
            profile.removing = true;
            let account = profile.account.clone();
            if state.selection == (Selection::Connection { id }) {
                state.selection = Selection::Disabled;
            }
            models.commit(&mut state, expected_revision, |db| {
                stage_cleanup(db, &account)
            })?;
            models.install(state, false);
            models.cleanup().await?;
            models.view()
        })
        .await
    }

    /// Explicit retry for old keys left behind by a failed or interrupted removal.
    pub async fn retry_cleanup(
        self: &Arc<Self>,
        expected_revision: u64,
    ) -> CoreResult<ConfigurationView> {
        self.run_update(CONFIGURATION_RESPONSE_TIMEOUT, move |models| async move {
            models.require_revision(expected_revision)?;
            models.cleanup().await?;
            models.view()
        })
        .await
    }

    fn require_revision(&self, expected: u64) -> CoreResult<SavedState> {
        if self.store.is_locked() {
            return Err(CoreError::PermissionRequired(
                "Open saved history before changing model connections".into(),
            ));
        }
        let state = self.store.with_connection(|db| Ok(read_state(db)?))?;
        if state.revision != expected {
            return Err(invalid(
                "Model settings changed. Refresh them before saving.",
            ));
        }
        Ok(state)
    }

    fn commit(
        &self,
        state: &mut SavedState,
        expected: u64,
        additional: impl FnOnce(&Connection) -> CoreResult<()>,
    ) -> CoreResult<()> {
        state.revision = expected
            .checked_add(1)
            .filter(|value| *value <= i64::MAX as u64)
            .ok_or_else(|| invalid("Model settings revision is exhausted"))?;
        validate_state(state)?;
        let json = serde_json::to_string(state)?;
        if json.len() > MAX_STATE_BYTES {
            return Err(invalid("Model settings exceed their storage bound"));
        }
        self.store.with_connection(|db| {
            let tx = db.transaction()?;
            if read_state(&tx)?.revision != expected { return Err(invalid("Model settings changed. Refresh them before saving.").into()); }
            additional(&tx)?;
            tx.execute("INSERT INTO model_configuration(id,revision,configuration) VALUES(1,?1,?2) ON CONFLICT(id) DO UPDATE SET revision=excluded.revision,configuration=excluded.configuration",
                params![state.revision as i64, json])?;
            crate::storage::write_audit(&tx, None, None, "model_configuration_changed", &serde_json::json!({"revision":state.revision,"selection":state.selection,"connection_count":state.connections.len(),"cloud_models_disabled":state.cloud_models_disabled}))?;
            tx.commit()?;
            Ok(())
        })
    }

    async fn cleanup(&self) -> CoreResult<()> {
        let accounts: Vec<String> = self.store.with_connection(|db| {
            let mut query = db.prepare(
                "SELECT account FROM model_credential_cleanup ORDER BY account LIMIT 64",
            )?;
            Ok(query
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?)
        })?;
        for account in accounts {
            validate_account(&account, None)?;
            let state = self.require_revision(self.view()?.revision)?;
            if state
                .connections
                .iter()
                .any(|profile| profile.account == account && !profile.removing)
            {
                return Err(CoreError::Storage(
                    "A queued model key is still in use; cleanup needs review".into(),
                ));
            }
            let secrets = self.secrets.clone();
            let target = account.clone();
            let vault_guard = self.vault_lane.clone().lock_owned().await;
            let deleted = tokio::task::spawn_blocking(move || secrets.delete(&target)).await;
            drop(vault_guard);
            if !matches!(deleted, Ok(Ok(()))) {
                continue;
            }
            self.store.with_connection(|db| {
                db.execute(
                    "DELETE FROM model_credential_cleanup WHERE account=?1",
                    [&account],
                )?;
                Ok(())
            })?;
        }
        let mut state = self.require_revision(self.view()?.revision)?;
        let before = state.connections.len();
        let pending: Vec<String> = self.store.with_connection(|db| {
            let mut query = db.prepare("SELECT account FROM model_credential_cleanup LIMIT 64")?;
            Ok(query
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?)
        })?;
        state
            .connections
            .retain(|profile| !profile.removing || pending.contains(&profile.account));
        if before != state.connections.len() {
            let expected = state.revision;
            self.commit(&mut state, expected, |_| Ok(()))?;
            self.install(state, false);
        }
        Ok(())
    }
}

fn same_binding(first: &SavedState, second: &SavedState) -> bool {
    if first.selection != second.selection
        || first.cloud_models_disabled != second.cloud_models_disabled
    {
        return false;
    }
    if first.selection == Selection::NativePackage {
        return first.native_package == second.native_package;
    }
    let Selection::Connection { id } = &first.selection else {
        return true;
    };
    let a = first.connections.iter().find(|profile| profile.id == *id);
    let b = second.connections.iter().find(|profile| profile.id == *id);
    matches!((a,b), (Some(a),Some(b)) if a.model == b.model && a.base_url == b.base_url && a.account == b.account && a.removing == b.removing)
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

fn validate_name(name: &str) -> CoreResult<()> {
    if name.trim() != name
        || name.is_empty()
        || name.len() > 64
        || name.chars().any(char::is_control)
    {
        return Err(invalid(
            "Use a connection name of 1–64 bytes without control characters",
        ));
    }
    Ok(())
}

fn validate_account(account: &str, id: Option<Uuid>) -> CoreResult<()> {
    let Some(parts) = account
        .strip_prefix(KEY_PREFIX)
        .and_then(|value| value.split_once('/'))
    else {
        return Err(invalid("Saved model key identity is invalid"));
    };
    let owner =
        Uuid::parse_str(parts.0).map_err(|_| invalid("Saved model key identity is invalid"))?;
    let generation =
        Uuid::parse_str(parts.1).map_err(|_| invalid("Saved model key identity is invalid"))?;
    if owner.is_nil() || generation.is_nil() || id.is_some_and(|id| id != owner) {
        return Err(invalid("Saved model key identity is invalid"));
    }
    Ok(())
}

fn validate_state(state: &SavedState) -> CoreResult<()> {
    if state.connections.len() > MAX_CONNECTIONS || state.revision > i64::MAX as u64 {
        return Err(invalid("Saved model configuration exceeds its bounds"));
    }
    let mut ids = std::collections::BTreeSet::new();
    for profile in &state.connections {
        if profile.id.is_nil() || !ids.insert(profile.id) {
            return Err(invalid("Saved model connections repeat an identity"));
        }
        validate_name(&profile.name)?;
        validate_account(&profile.account, Some(profile.id))?;
        OpenAIResponsesProvider::validate_configuration(&profile.model, &profile.base_url)?;
    }
    if let Selection::Connection { id } = state.selection
        && !state
            .connections
            .iter()
            .any(|profile| profile.id == id && !profile.removing)
    {
        return Err(invalid("The selected model connection is unavailable"));
    }
    if let Some(package) = &state.native_package
        && (!valid_native_path(&package.directory)
            || !sage_inference_protocol::valid_sha256_hex(&package.manifest_sha256))
    {
        return Err(invalid(
            "The saved native model package identity is invalid",
        ));
    }
    if state.selection == Selection::NativePackage && state.native_package.is_none() {
        return Err(invalid("Load a signed local model package first"));
    }
    Ok(())
}

fn valid_native_path(path: &std::path::Path) -> bool {
    path.is_absolute()
        && path
            .to_str()
            .is_some_and(|text| text.len() <= 3072 && !text.chars().any(char::is_control))
}

fn read_state(db: &Connection) -> CoreResult<SavedState> {
    let row: Option<(i64, Option<String>)> = db.query_row(
        "SELECT revision,CASE WHEN length(CAST(configuration AS BLOB))<=32768 THEN configuration ELSE NULL END FROM model_configuration WHERE id=1", [],
        |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
    let Some((revision, json)) = row else {
        return Ok(SavedState::default());
    };
    let json = json.ok_or_else(|| invalid("Saved model settings exceed their bound"))?;
    let state: SavedState =
        serde_json::from_str(&json).map_err(|_| invalid("Saved model settings are malformed"))?;
    if revision < 0 || state.revision != revision as u64 {
        return Err(invalid("Saved model revision is inconsistent"));
    }
    validate_state(&state)?;
    Ok(state)
}

pub(crate) fn inventory_count(db: &Connection) -> CoreResult<u64> {
    let state = read_state(db)?;
    Ok(state.connections.len() as u64 + u64::from(state.native_package.is_some()))
}

fn stage_cleanup(db: &Connection, account: &str) -> CoreResult<()> {
    validate_account(account, None)?;
    let changed = db.execute("INSERT OR IGNORE INTO model_credential_cleanup(account) SELECT ?1 WHERE (SELECT COUNT(*) FROM model_credential_cleanup) < ?2", params![account,MAX_CLEANUP])?;
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM model_credential_cleanup WHERE account=?1)",
        [account],
        |row| row.get(0),
    )?;
    if changed == 0 && !exists {
        return Err(CoreError::Busy(
            "Finish pending model-key cleanup before saving more connections".into(),
        ));
    }
    Ok(())
}

impl LocalStore {
    pub(crate) fn migrate_model_configuration(&self) -> CoreResult<()> {
        self.with_connection(|db| { db.execute_batch(
            "CREATE TABLE IF NOT EXISTS model_configuration(id INTEGER PRIMARY KEY CHECK(id=1),revision INTEGER NOT NULL,configuration TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS model_credential_cleanup(account TEXT PRIMARY KEY NOT NULL);"
        )?; Ok(()) })
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn switching_local_models_removes_a_waiting_turn_before_dispatch() {
        use std::task::{Context, Waker};

        let (_root, _store, _vault, models) = fixture();
        let mut local = input(Uuid::new_v4(), 0, true);
        local.base_url = "http://127.0.0.1:11434/api/chat".into();
        local.api_key.clear();
        let view = models.save(local).await.unwrap();
        let selected = models.pin().await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let active = selected
            .reserve_generation(Priority::Background, deadline)
            .await
            .unwrap()
            .unwrap();
        let mut queued = Box::pin(selected.reserve_generation(Priority::Interactive, deadline));
        assert!(
            queued
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert_eq!(models.waiting_generations(Priority::Interactive), 1);
        models
            .select_for_action(Selection::Disabled, view.revision)
            .unwrap();
        assert!(matches!(queued.await, Err(CoreError::Model(_))));
        assert_eq!(models.waiting_generations(Priority::Interactive), 0);
        drop(active);
    }

    #[tokio::test]
    async fn task_selection_never_queues_a_detached_update_behind_busy_settings() {
        let (_root, _store, _vault, models) = fixture();
        let guard = models.lane.lock().await;
        assert!(matches!(
            models.select_for_action(Selection::Disabled, 0),
            Err(CoreError::Busy(_))
        ));
        drop(guard);
        assert_eq!(models.view().unwrap().revision, 0);
        assert_eq!(models.view().unwrap().selection, Selection::Startup);
        models.select_for_action(Selection::Disabled, 0).unwrap();
        assert_eq!(
            models.durable_view().unwrap().selection,
            Selection::Disabled
        );
    }
    #[tokio::test]
    async fn a_keyless_local_connection_is_persisted_and_never_reuses_a_different_servers_key() {
        let (_root, store, vault, models) = fixture();
        let id = Uuid::new_v4();
        let mut local = input(id, 0, true);
        local.base_url = "http://127.0.0.1:11434/v1/chat/completions".into();
        local.model = "Qwen/Qwen3.5-4B".into();
        local.api_key.clear();
        let view = models.save(local).await.unwrap();
        assert_eq!(
            view.connections[0].endpoint,
            "http://127.0.0.1:11434/v1/chat/completions"
        );
        let selected = models.pin().await.unwrap();
        assert!(selected.provider.descriptor().local);
        assert!(selected.provider.data_destination().unwrap().is_none());
        let previous_account = state(&store).connections[0].account.clone();
        let mut changed = input(id, view.revision, true);
        changed.base_url = "http://127.0.0.1:8000/v1/responses".into();
        changed.api_key.clear();
        models.save(changed).await.unwrap();
        let profile = state(&store).connections[0].clone();
        assert_ne!(profile.account, previous_account);
        let secret = vault.memory.get(&profile.account).unwrap().unwrap();
        let credential: StoredCredential = serde_json::from_slice(secret.expose()).unwrap();
        assert!(credential.api_key.is_empty());
        assert_eq!(credential.endpoint, "http://127.0.0.1:8000/v1/responses");
        assert!(selected.ensure_current().is_err());
    }
    use super::*;
    use crate::secrets::testing::MemorySecretStore;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::time::{Duration, timeout};

    #[derive(Default)]
    struct Vault {
        memory: MemorySecretStore,
        fail_set: AtomicBool,
        fail_delete: AtomicBool,
        gets: AtomicUsize,
        block_get: AtomicBool,
        block_set: AtomicBool,
        entered: tokio::sync::Notify,
        release: (std::sync::Mutex<bool>, std::sync::Condvar),
    }

    impl SecretStore for Vault {
        fn get(&self, account: &str) -> CoreResult<Option<SecretBytes>> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            if self.block_get.load(Ordering::SeqCst) {
                self.entered.notify_one();
                let mut released = self.release.0.lock().unwrap();
                while !*released {
                    released = self.release.1.wait(released).unwrap();
                }
            }
            self.memory.get(account)
        }
        fn set(&self, account: &str, secret: &SecretBytes) -> CoreResult<()> {
            if self.block_set.load(Ordering::SeqCst) {
                self.entered.notify_one();
                let mut released = self.release.0.lock().unwrap();
                while !*released {
                    released = self.release.1.wait(released).unwrap();
                }
            }
            if self.fail_set.load(Ordering::SeqCst) {
                return Err(CoreError::SecretStore("fixture write refusal".into()));
            }
            self.memory.set(account, secret)
        }
        fn delete(&self, account: &str) -> CoreResult<()> {
            if self.fail_delete.load(Ordering::SeqCst) {
                return Err(CoreError::SecretStore("fixture delete refusal".into()));
            }
            self.memory.delete(account)
        }
    }

    struct ReleaseVaultGet(Arc<Vault>);
    impl Drop for ReleaseVaultGet {
        fn drop(&mut self) {
            *self.0.release.0.lock().unwrap() = true;
            self.0.release.1.notify_all();
        }
    }

    fn fixture() -> (
        tempfile::TempDir,
        LocalStore,
        Arc<Vault>,
        Arc<ModelConfiguration>,
    ) {
        let root = tempfile::tempdir().unwrap();
        let store = LocalStore::open_encrypted(
            &root.path().join("settings.db"),
            &SecretBytes::new(vec![17; 32]),
        )
        .unwrap();
        let vault = Arc::new(Vault::default());
        let models = ModelConfiguration::new(
            store.clone(),
            vault.clone(),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        (root, store, vault, models)
    }

    fn input(id: Uuid, revision: u64, select: bool) -> SaveConnection {
        SaveConnection {
            id,
            expected_revision: revision,
            name: "Fixture service".into(),
            model: "fixture-model".into(),
            base_url: "https://example.com/v1".into(),
            api_key: Zeroizing::new("fixture-model-key-canary".into()),
            select,
        }
    }

    fn state(store: &LocalStore) -> SavedState {
        store.with_connection(|db| Ok(read_state(db)?)).unwrap()
    }

    #[tokio::test]
    async fn persists_only_metadata_and_loads_keys_lazily_after_reopen() {
        let (_root, store, vault, models) = fixture();
        let id = Uuid::new_v4();
        let view = models.save(input(id, 0, true)).await.unwrap();
        assert_eq!(view.revision, 1);
        assert_eq!(view.selection, Selection::Connection { id });
        assert_eq!(
            view.connections[0].endpoint,
            "https://example.com/v1/responses"
        );
        assert_eq!(vault.gets.load(Ordering::SeqCst), 0);
        let json = store
            .with_connection(|db| {
                Ok(
                    db.query_row("SELECT configuration FROM model_configuration", [], |row| {
                        row.get::<_, String>(0)
                    })?,
                )
            })
            .unwrap();
        assert!(!json.contains("fixture-model-key-canary"));
        assert!(!format!("{view:?}").contains("fixture-model-key-canary"));
        assert!(!format!("{view:?}").contains(KEY_PREFIX));
        let reopened =
            ModelConfiguration::new(store, vault.clone(), Arc::new(UnconfiguredModelProvider))
                .unwrap();
        assert_eq!(
            vault.gets.load(Ordering::SeqCst),
            0,
            "metadata restoration must not read credential files"
        );
        let lease = reopened.pin().await.unwrap();
        assert_eq!(
            lease.provider.data_destination().unwrap().as_deref(),
            Some("https://example.com/v1/responses")
        );
        assert_eq!(vault.gets.load(Ordering::SeqCst), 1);
        reopened.pin().await.unwrap();
        assert_eq!(
            vault.gets.load(Ordering::SeqCst),
            1,
            "warm model turns reuse the selected credential"
        );
    }

    #[tokio::test]
    async fn endpoint_changes_need_a_new_key_and_stale_edits_cannot_write() {
        let (_root, store, vault, models) = fixture();
        let id = Uuid::new_v4();
        models.save(input(id, 0, true)).await.unwrap();
        let old_account = state(&store).connections[0].account.clone();
        let mut changed = input(id, 1, true);
        changed.api_key.clear();
        changed.base_url = "https://other.example/v1".into();
        assert!(models.save(changed).await.is_err());
        assert_eq!(state(&store).revision, 1);
        assert!(vault.memory.get(&old_account).unwrap().is_some());
        assert!(models.save(input(id, 0, true)).await.is_err());
        let mut rename = input(id, 1, true);
        rename.api_key.clear();
        rename.name = "Renamed".into();
        let view = models.save(rename).await.unwrap();
        assert_eq!(view.connections[0].name, "Renamed");
        assert_eq!(state(&store).connections[0].account, old_account);
        assert_eq!(models.descriptor().display_name, "Renamed");
    }

    #[tokio::test]
    async fn editing_the_selected_connection_can_turn_model_answers_off() {
        let (_root, _store, _vault, models) = fixture();
        let id = Uuid::new_v4();
        models.save(input(id, 0, true)).await.unwrap();
        let lease = models.pin().await.unwrap();
        let mut edit = input(id, 1, false);
        edit.api_key.clear();
        assert_eq!(
            models.save(edit).await.unwrap().selection,
            Selection::Disabled
        );
        assert!(lease.ensure_current().is_err());
    }

    #[tokio::test]
    async fn failed_rotation_cleanup_has_an_explicit_retry_without_deleting_the_current_key() {
        let (_root, store, vault, models) = fixture();
        let id = Uuid::new_v4();
        models.save(input(id, 0, true)).await.unwrap();
        let old = state(&store).connections[0].account.clone();
        vault.fail_delete.store(true, Ordering::SeqCst);
        let updated = models.save(input(id, 1, true)).await.unwrap();
        let current = state(&store).connections[0].account.clone();
        assert_ne!(old, current);
        assert_eq!(updated.pending_cleanup, 1);
        vault.fail_delete.store(false, Ordering::SeqCst);
        assert!(
            models.retry_cleanup(1).await.is_err(),
            "stale retry cannot touch the vault"
        );
        assert!(vault.memory.get(&old).unwrap().is_some());
        let settled = models.retry_cleanup(updated.revision).await.unwrap();
        assert_eq!(settled.pending_cleanup, 0);
        assert!(vault.memory.get(&old).unwrap().is_none());
        assert!(vault.memory.get(&current).unwrap().is_some());
        assert_eq!(settled.selection, Selection::Connection { id });
    }

    #[tokio::test]
    async fn selection_changes_revoke_leases_and_inactive_edits_do_not() {
        let (_root, _store, _vault, models) = fixture();
        let first = Uuid::new_v4();
        models.save(input(first, 0, true)).await.unwrap();
        let lease = models.pin().await.unwrap();
        models.save(input(Uuid::new_v4(), 1, false)).await.unwrap();
        lease.ensure_current().unwrap();
        models.select(Selection::Disabled, 2).await.unwrap();
        assert!(lease.ensure_current().is_err());
        timeout(Duration::from_secs(1), lease.revoked())
            .await
            .unwrap();
        assert_eq!(
            lease.provider.data_destination().unwrap().as_deref(),
            Some("https://example.com/v1/responses"),
            "a retained lease must never redirect to a new provider"
        );
        assert_eq!(
            models.pin().await.unwrap().provider.descriptor().id,
            "unconfigured"
        );
    }

    #[tokio::test]
    async fn failed_key_save_preserves_the_current_connection() {
        let (_root, store, vault, models) = fixture();
        let id = Uuid::new_v4();
        models.save(input(id, 0, true)).await.unwrap();
        let original = state(&store).connections[0].account.clone();
        let lease = models.pin().await.unwrap();
        vault.fail_set.store(true, Ordering::SeqCst);
        assert!(models.save(input(id, 1, true)).await.is_err());
        assert_eq!(state(&store).revision, 1);
        assert_eq!(state(&store).connections[0].account, original);
        lease.ensure_current().unwrap();
        assert_eq!(models.view().unwrap().pending_cleanup, 0);
    }

    #[tokio::test]
    async fn removal_revokes_before_deletion_and_can_recover_a_failed_key_delete() {
        let (_root, store, vault, models) = fixture();
        let id = Uuid::new_v4();
        models.save(input(id, 0, true)).await.unwrap();
        let account = state(&store).connections[0].account.clone();
        let lease = models.pin().await.unwrap();
        vault.fail_delete.store(true, Ordering::SeqCst);
        let pending = models.remove(id, 1).await.unwrap();
        assert_eq!(pending.selection, Selection::Disabled);
        assert!(pending.connections[0].removing);
        assert_eq!(pending.pending_cleanup, 1);
        assert!(lease.ensure_current().is_err());
        assert!(vault.memory.get(&account).unwrap().is_some());
        vault.fail_delete.store(false, Ordering::SeqCst);
        let removed = models.remove(id, pending.revision).await.unwrap();
        assert!(removed.connections.is_empty());
        assert_eq!(removed.pending_cleanup, 0);
        assert!(vault.memory.get(&account).unwrap().is_none());
    }

    #[tokio::test]
    async fn credential_envelope_refuses_a_substituted_endpoint_or_connection() {
        let (_root, store, vault, models) = fixture();
        let id = Uuid::new_v4();
        models.save(input(id, 0, true)).await.unwrap();
        let mut altered = state(&store);
        altered.connections[0].base_url = "https://other.example/v1".into();
        let json = serde_json::to_string(&altered).unwrap();
        store
            .with_connection(|db| {
                db.execute("UPDATE model_configuration SET configuration=?1", [json])?;
                Ok(())
            })
            .unwrap();
        let reopened = ModelConfiguration::new(
            store.clone(),
            vault.clone(),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        assert!(reopened.pin().await.is_err());
        let account = altered.connections[0].account.clone();
        let key = vault.memory.get(&account).unwrap().unwrap();
        altered.connections[0].id = Uuid::new_v4();
        assert!(provider_from_credential(&altered.connections[0], &key).is_err());
    }

    #[tokio::test]
    async fn cancelled_credential_wait_does_not_create_another_credential_job() {
        let (_root, store, vault, models) = fixture();
        models.save(input(Uuid::new_v4(), 0, true)).await.unwrap();
        let reopened =
            ModelConfiguration::new(store, vault.clone(), Arc::new(UnconfiguredModelProvider))
                .unwrap();
        vault.block_get.store(true, Ordering::SeqCst);
        let _release_on_exit = ReleaseVaultGet(vault.clone());
        let first_models = reopened.clone();
        let first = tokio::spawn(async move { first_models.pin().await });
        timeout(Duration::from_secs(2), vault.entered.notified())
            .await
            .unwrap();
        first.abort();
        match first.await {
            Err(error) => assert!(error.is_cancelled()),
            Ok(_) => panic!("the cancelled credential waiter completed"),
        }
        let second = tokio::spawn(async move { reopened.pin().await });
        *vault.release.0.lock().unwrap() = true;
        vault.release.1.notify_all();
        timeout(Duration::from_secs(2), second)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(vault.gets.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn response_timeout_retains_one_accepted_change_and_rejects_more_credential_jobs() {
        let (_root, _store, vault, models) = fixture();
        vault.block_set.store(true, Ordering::SeqCst);
        let release = ReleaseVaultGet(vault.clone());
        let id = Uuid::new_v4();
        let pending = models.clone();
        let request = tokio::spawn(async move {
            pending
                .run_update(Duration::from_millis(30), move |models| async move {
                    models.save_owned(input(id, 0, true)).await
                })
                .await
        });
        timeout(Duration::from_secs(2), vault.entered.notified())
            .await
            .unwrap();
        assert!(matches!(request.await.unwrap(), Err(CoreError::Timeout(_))));
        assert_eq!(models.view().unwrap().revision, 0);
        assert!(matches!(
            models.save(input(Uuid::new_v4(), 0, true)).await,
            Err(CoreError::Busy(_))
        ));
        drop(release);
        let guard = timeout(Duration::from_secs(2), models.lane.lock())
            .await
            .unwrap();
        drop(guard);
        let view = models.view().unwrap();
        assert_eq!(view.revision, 1);
        assert_eq!(view.selection, Selection::Connection { id });
        assert_eq!(view.connections.len(), 1);
        assert_eq!(view.pending_cleanup, 0);
    }

    #[tokio::test]
    async fn selection_changes_cancel_key_waits_and_serialize_reads_across_connections() {
        let (_root, store, vault, models) = fixture();
        let first_id = Uuid::new_v4();
        let second_id = Uuid::new_v4();
        models.save(input(first_id, 0, true)).await.unwrap();
        models.save(input(second_id, 1, false)).await.unwrap();
        let reopened =
            ModelConfiguration::new(store, vault.clone(), Arc::new(UnconfiguredModelProvider))
                .unwrap();
        vault.block_get.store(true, Ordering::SeqCst);
        let release_on_exit = ReleaseVaultGet(vault.clone());
        let first_models = reopened.clone();
        let first = tokio::spawn(async move { first_models.pin().await });
        timeout(Duration::from_secs(2), vault.entered.notified())
            .await
            .unwrap();
        reopened
            .select(Selection::Connection { id: second_id }, 2)
            .await
            .unwrap();
        assert!(
            timeout(Duration::from_millis(500), first)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        let second_binding = reopened.runtime.read().unwrap().binding.clone();
        let second_models = reopened.clone();
        let second = tokio::spawn(async move { second_models.pin().await });
        // The first accepted OS read is still blocked; a new connection must
        // share its vault lane rather than opening another credential prompt.
        timeout(Duration::from_secs(2), async {
            while second_binding.loading.try_lock().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(vault.gets.load(Ordering::SeqCst), 1);
        reopened.select(Selection::Disabled, 3).await.unwrap();
        assert!(
            timeout(Duration::from_millis(500), second)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        drop(release_on_exit);
        let guard = timeout(Duration::from_secs(2), reopened.vault_lane.lock())
            .await
            .unwrap();
        drop(guard);
        tokio::task::yield_now().await;
        assert_eq!(
            vault.gets.load(Ordering::SeqCst),
            1,
            "revoked queued reads must not touch the vault"
        );
    }

    #[tokio::test]
    async fn corrupted_settings_cannot_fall_back_to_a_startup_provider() {
        let (_root, store, vault, models) = fixture();
        store
            .with_connection(|db| {
                db.execute(
                    "INSERT INTO model_configuration VALUES(1,1,'invalid json')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(models.restore().is_err());
        assert!(models.pin().await.is_err());
        assert!(models.view().is_err());
        let reopened =
            ModelConfiguration::new(store, vault.clone(), Arc::new(UnconfiguredModelProvider))
                .unwrap();
        assert!(reopened.pin().await.is_err());
        assert_eq!(vault.gets.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cleanup_quota_is_atomic_and_existing_removals_remain_retryable() {
        let (_root, store, _vault, _models) = fixture();
        let accounts: Vec<_> = (0..64)
            .map(|_| format!("{KEY_PREFIX}{}/{}", Uuid::new_v4(), Uuid::new_v4()))
            .collect();
        for account in &accounts {
            store
                .with_connection(|db| {
                    stage_cleanup(db, account)?;
                    Ok(())
                })
                .unwrap();
        }
        store
            .with_connection(|db| {
                stage_cleanup(db, &accounts[0])?;
                Ok(())
            })
            .unwrap();
        assert!(
            store
                .with_connection(|db| {
                    stage_cleanup(
                        db,
                        &format!("{KEY_PREFIX}{}/{}", Uuid::new_v4(), Uuid::new_v4()),
                    )?;
                    Ok(())
                })
                .is_err()
        );
        assert!(validate_account("database-v2", None).is_err());
        assert!(validate_account(&accounts[0], Some(Uuid::new_v4())).is_err());
    }
}
