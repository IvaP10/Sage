//! Bounded execution admission and resource-level effect ownership.
//!
//! Disjoint prepared targets can run concurrently. Reads share ownership of an
//! exact resource, writes exclude reads and writes of that resource, directory
//! listings exclude child creation, and Undo fences every Sage dispatch. The
//! broker still owns policy and authority.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{
    OwnedRwLockReadGuard, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, Semaphore,
};

use crate::contracts::{PreparedAction, PreparedTarget};
use crate::domain::Action;
use crate::error::{CoreError, CoreResult};

const MAX_ACTIVE_DISPATCHES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Shared,
    Exclusive,
}

impl Access {
    fn merge(&mut self, other: Self) {
        if other == Self::Exclusive {
            *self = Self::Exclusive;
        }
    }
}

struct Footprint {
    resources: BTreeMap<String, Access>,
}

impl Footprint {
    fn from_prepared(prepared: &PreparedAction) -> CoreResult<Self> {
        let mut footprint = Self {
            resources: BTreeMap::new(),
        };
        let mut add = |key: String, access: Access| {
            footprint
                .resources
                .entry(key)
                .and_modify(|current| current.merge(access))
                .or_insert(access);
        };
        match (&prepared.intent.proposal.action, &prepared.target) {
            (Action::ComposeImagePdf { .. }, PreparedTarget::ImagePdf { review })
            | (Action::MergePdfDocuments { .. }, PreparedTarget::PdfMerge { review }) => {
                for source in &review.sources {
                    add(format!("file-identity:{}", source.stamp.identity_key()), Access::Shared);
                }
                add(file_key(&review.destination, None), Access::Exclusive);
                add(add_parent_namespace(&review.destination)?, Access::Shared);
            }
            (Action::ExportPdfTables { .. }, PreparedTarget::PdfTables { review }) => {
                add(format!("file-identity:{}", review.stamp.identity_key()), Access::Shared);
                add(file_key(&review.destination, None), Access::Exclusive);
                add(add_parent_namespace(&review.destination)?, Access::Shared);
            }
            (Action::ReviewDocumentCollection { .. }, PreparedTarget::DocumentReview { review }) => {
                for key in review.source_identities() {
                    add(format!("file-identity:{key}"), Access::Shared);
                }
                add(namespace_key(&review.folder), Access::Shared);
                add(file_key(&review.destination, None), Access::Exclusive);
                add(add_parent_namespace(&review.destination)?, Access::Shared);
            }
            (Action::ShowPdfMatch { .. }, PreparedTarget::PdfNavigation { review }) => {
                add("desktop:foreground".into(), Access::Exclusive);
                add(format!("file-identity:{}", review.stamp.identity_key()), Access::Shared);
            }
            (Action::WatchBrowserDownload { .. }, PreparedTarget::BrowserDownload { review }) => {
                add(review.lock_key(), Access::Shared);
                add(file_key(&review.canonical_path, None), Access::Shared);
            }
            (Action::WatchEditor { .. }, PreparedTarget::EditorWatch { review }) => {
                add("native:editor-watch".into(), Access::Exclusive);
                add(format!("application:{}", review.target.identifier), Access::Shared);
            }
            (Action::OpenLocalItem { path, .. }, PreparedTarget::LocalItemOpen { review }) if path == &review.path => {
                // Focus must settle in the exact app while its selected item is stable.
                add("desktop:foreground".into(), Access::Exclusive);
                add(format!("application:{}", review.application.identifier), Access::Exclusive);
                add(format!("file-identity:{}", review.stamp.identity_key()), Access::Shared);
            }
            (Action::InsertDocumentImage { .. }, PreparedTarget::DocumentImage { review }) => {
                add("desktop:foreground".into(), Access::Shared);
                add(format!("application:{}", review.target.identifier), Access::Exclusive);
                add(format!("file-identity:{}", review.stamp.identity_key()), Access::Shared);
                if let Some(path) = &review.anchor.document_path {
                    add(file_key(path, None), Access::Exclusive);
                }
            }
            (Action::SetEditorLineWrap { .. }, PreparedTarget::Application { identity }) => {
                add("desktop:foreground".into(), Access::Exclusive);
                add(format!("application:{}", identity.identifier), Access::Exclusive);
            }
            (Action::ShareWithDevice { .. }, PreparedTarget::AirDropShare { .. }) => {
                add("sage:airdrop".into(), Access::Exclusive);
                add("sage:devices".into(), Access::Shared);
            }
            (Action::ShareWithCompanion { .. } | Action::ShareWithDevice { .. }, PreparedTarget::CompanionShare { review }) => {
                add(format!("companion:{}", review.session_id), Access::Exclusive);
                add("sage:devices".into(), Access::Shared);
            }
            (Action::OpenConversation { .. }, PreparedTarget::SageState {key}) if key=="conversation_view" => {
                add("sage:conversation_view".into(),Access::Exclusive);
                add("sage:conversations".into(),Access::Shared);
            }
            (Action::FindApplicationCapabilities { .. }, PreparedTarget::SageState { key })
                if key == crate::application_capabilities::RESOURCE =>
            {
                add("sage:installed_application_capabilities".into(), Access::Shared);
            }
            (Action::SaveWorkSession { .. }, PreparedTarget::SageState { key })
                if key == crate::workspace_capture::RESOURCE_KEY =>
            {
                add(format!("sage:{key}"), Access::Exclusive);
            }
            (Action::InspectFileActivity { .. }, PreparedTarget::SageState { key })
                if key == crate::file_activity::RESOURCE =>
            {
                add(format!("sage:{key}"), Access::Shared);
            }
            (Action::InspectStoredData {}, PreparedTarget::SageState { key })
                if key == crate::stored_data::RESOURCE =>
            {
                add(format!("sage:{key}"), Access::Shared);
            }
            (Action::DisableSageFeature { .. }, PreparedTarget::SageState { key }) => {
                add(format!("sage:{key}"), Access::Exclusive);
            }
            (action, PreparedTarget::SageState { key }) if crate::memory_control::is_control(action) && key == crate::memory_control::RESOURCE_KEY => {
                add("sage:memories".into(), if crate::memory_control::is_read(action) { Access::Shared } else { Access::Exclusive });
            }
            (action, PreparedTarget::SageState { key }) if crate::device_control::is_control(action) && key == crate::device_control::RESOURCE_KEY => {
                add("sage:devices".into(), if crate::device_control::is_read(action) { Access::Shared } else { Access::Exclusive });
            }
            (Action::CreateSchedule { .. },PreparedTarget::SageState { key }) if key=="schedules" => {
                add("sage:schedules".into(),Access::Exclusive);
            }
            (Action::OrganizeFolder { organization }, PreparedTarget::FolderOrganization { root }) if root == &organization.root => {
                add(namespace_key(root), Access::Exclusive);
            }
            (action, PreparedTarget::SageState { key })
                if crate::model_control::is_control(action) && key == "models" =>
            {
                add(
                    "sage:models".into(),
                    if matches!(action, Action::InspectModelConnections {}) {
                        Access::Shared
                    } else {
                        Access::Exclusive
                    },
                );
            }
            (action, PreparedTarget::SageState { key })
                if crate::conversation_control::is_control(action) =>
            {
                if *key != crate::conversation_control::resource_key(action)? {
                    return Err(CoreError::CapabilityRejected(
                        "Conversation target changed".into(),
                    ));
                }
                add(
                    "sage:conversations".into(),
                    if matches!(action, Action::SearchConversations { .. }) {
                        Access::Shared
                    } else {
                        Access::Exclusive
                    },
                );
            }
            (Action::ChangeSetting { .. }, PreparedTarget::SystemAudio { anchor }) => {
                crate::system_audio::AudioAnchor::from_proposal(&prepared.intent.proposal)?;
                add("audio:default-output".into(), Access::Exclusive);
                add(
                    format!("audio:device:{}", anchor.before.uid_sha256),
                    Access::Exclusive,
                );
            }
            (
                Action::ReadFile { path, .. } | Action::ReadImageText { path },
                PreparedTarget::File {
                    path: prepared_path,
                    before,
                },
            ) if path == prepared_path => {
                add(file_key(path, before.as_ref()), Access::Shared);
            }
            (
                Action::ListDirectory { path, .. },
                PreparedTarget::File {
                    path: prepared_path,
                    before,
                },
            ) if path == prepared_path => {
                add(file_key(path, before.as_ref()), Access::Shared);
                add(namespace_key(path), Access::Exclusive);
            }
            (
                Action::SearchFiles { root, .. },
                PreparedTarget::File {
                    path: prepared_path,
                    before,
                },
            ) if root == prepared_path => {
                add(file_key(root, before.as_ref()), Access::Shared);
                add(namespace_key(root), Access::Exclusive);
            }
            (
                Action::WriteFile { path, .. },
                PreparedTarget::File {
                    path: prepared_path,
                    before,
                },
            ) if path == prepared_path => {
                add(file_key(path, before.as_ref()), Access::Exclusive);
                if before.is_none() {
                    add(add_parent_namespace(path)?, Access::Shared);
                }
            }
            (
                Action::CreateFolder { path },
                PreparedTarget::File {
                    path: prepared_path,
                    before,
                },
            ) if path == prepared_path => {
                add(file_key(path, before.as_ref()), Access::Exclusive);
                add(add_parent_namespace(path)?, Access::Shared);
            }
            (
                Action::DeleteFile { path },
                PreparedTarget::File {
                    path: prepared_path,
                    before,
                },
            ) if path == prepared_path => {
                add(file_key(path, before.as_ref()), Access::Exclusive);
                add(add_parent_namespace(path)?, Access::Shared);
            }
            (
                Action::CopyFile {
                    source,
                    destination,
                },
                PreparedTarget::FilePair {
                    source: prepared_source,
                    destination: prepared_destination,
                    source_before,
                    destination_before,
                    ..
                },
            ) if source == prepared_source && destination == prepared_destination => {
                add(file_key(source, Some(source_before)), Access::Shared);
                add(
                    file_key(destination, destination_before.as_ref()),
                    Access::Exclusive,
                );
                add(add_parent_namespace(destination)?, Access::Shared);
            }
            (
                Action::MoveFile {
                    source,
                    destination,
                },
                PreparedTarget::FilePair {
                    source: prepared_source,
                    destination: prepared_destination,
                    source_before,
                    destination_before,
                    ..
                },
            ) if source == prepared_source && destination == prepared_destination => {
                add(file_key(source, Some(source_before)), Access::Exclusive);
                add(
                    file_key(destination, destination_before.as_ref()),
                    Access::Exclusive,
                );
                add(add_parent_namespace(source)?, Access::Shared);
                add(add_parent_namespace(destination)?, Access::Shared);
            }
            (
                Action::CompareFiles { first, second },
                PreparedTarget::FilePair {
                    source: prepared_first,
                    destination: prepared_second,
                    source_before,
                    destination_before: Some(second_before),
                    ..
                },
            ) if first == prepared_first && second == prepared_second => {
                add(file_key(first, Some(source_before)), Access::Shared);
                add(file_key(second, Some(second_before)), Access::Shared);
            }
            (
                Action::ResearchPublic { .. },
                PreparedTarget::PublicResearch { target },
            ) if crate::public_research::Target::from_action(&prepared.intent.proposal.action)? == *target => {
                for route in &target.routes {
                    let parsed = crate::network::public_url(route)?;
                    add(format!("network:{}", parsed.origin().ascii_serialization()), Access::Shared);
                }
            }
            (
                Action::FetchPublic {
                    url: requested_url, ..
                },
                PreparedTarget::Network { url },
            ) if requested_url == url => {
                let parsed = url::Url::parse(url).map_err(|_| {
                    CoreError::InvalidAction("Prepared fetch URL is invalid".into())
                })?;
                if !parsed.username().is_empty() || parsed.password().is_some() {
                    return Err(CoreError::PolicyDenied(
                        "Prepared fetch targets cannot contain credentials".into(),
                    ));
                }
                add(
                    format!("network:{}", parsed.origin().ascii_serialization()),
                    Access::Shared,
                );
            }
            (
                Action::OpenBrowserTab {
                    url: requested_url, ..
                },
                PreparedTarget::Network { url },
            ) if requested_url == url => {
                if crate::browser_launch::is_chrome_internal_page(url) {
                    add(format!("browser-internal:{url}"), Access::Shared);
                } else {
                    let origin = crate::browser_launch::resource_origin(url)?;
                    add(format!("network:{origin}"), Access::Shared);
                }
                // Chrome opening activates the browser and therefore shares
                // the same foreground fence as native app activation.
                add("desktop:foreground".into(), Access::Exclusive);
            }
            (
                Action::EditApplication {
                    application: Some(application),
                    ..
                }
                | Action::ControlApplicationWindow {
                    application: Some(application),
                    ..
                }
                | Action::OpenApplication { application }
                | Action::CloseApplication { application }
                | Action::OpenUserFolder { application, .. }
                | Action::InspectApplication { application }
                | Action::SetApplicationControl { application, .. }
                | Action::ActivateApplicationControl { application, .. }
                | Action::SetApplicationToggle { application, .. }
                | Action::TypeText { application, .. },
                PreparedTarget::Application { identity },
            ) if application == &identity.identifier => {
                add(
                    format!("application:{}", identity.identifier),
                    Access::Exclusive,
                );
                // These operations depend on or change the shared foreground.
                // Different application identities do not make them compatible.
                add("desktop:foreground".into(), Access::Exclusive);
                if let Action::EditApplication { operation, .. } = &prepared.intent.proposal.action
                    && operation.uses_clipboard()
                {
                    add("desktop:clipboard".into(), Access::Exclusive);
                }
            }
            (
                Action::NavigateUrl { .. }
                | Action::InspectBrowserPage {}
                | Action::InspectBrowserForm {}
                | Action::FillBrowserForm { .. }
                | Action::SearchBrowserPage { .. }
                | Action::FindBrowserText { .. }
                | Action::FollowBrowserLink { .. }
                | Action::ActivateBrowserControl { .. }
                | Action::SetBrowserControl { .. }
                | Action::FillBrowserField { .. }
                | Action::SelectBrowserOption { .. }
                | Action::ScrollBrowserPage { .. }
                | Action::BrowserTabControl { .. },
                PreparedTarget::Browser { document },
            ) => {
                add(
                    format!("browser:{}:{}", document.window_id, document.tab_id),
                    Access::Exclusive,
                );
                add(
                    "desktop:foreground".into(),
                    if matches!(
                        prepared.intent.proposal.action,
                        Action::InspectBrowserPage {} | Action::InspectBrowserForm {}
                    ) {
                        Access::Shared
                    } else {
                        Access::Exclusive
                    },
                );
            }
            (Action::AskUser { .. }, PreparedTarget::User) => {}
            _ => {
                return Err(CoreError::CapabilityRejected(
                    "Effect ownership target does not match the prepared action".into(),
                ));
            }
        }
        Ok(footprint)
    }
}

fn file_key(path: &std::path::Path, identity: Option<&crate::contracts::FileIdentity>) -> String {
    match identity.map(|identity| identity.key.as_str()) {
        Some(key) if !key.is_empty() => format!("file-identity:{key}"),
        _ => format!("file-path:{}", path.to_string_lossy()),
    }
}

fn namespace_key(path: &std::path::Path) -> String {
    format!("directory-namespace:{}", path.to_string_lossy())
}

fn add_parent_namespace(path: &std::path::Path) -> CoreResult<String> {
    path.parent()
        .map(namespace_key)
        .ok_or_else(|| CoreError::InvalidAction("Prepared file has no parent directory".into()))
}

enum LockGuard {
    Shared { _guard: OwnedRwLockReadGuard<()> },
    Exclusive { _guard: OwnedRwLockWriteGuard<()> },
}

/// RAII lease held from final target revalidation through fresh verification.
pub(crate) struct EffectLease {
    _resources: Vec<LockGuard>,
    _dispatch_slot: Option<OwnedSemaphorePermit>,
    // Keep the global fence last so it is released after every resource lock.
    _global: Option<LockGuard>,
}

/// Bounded scheduler for Sage action effects. Weak entries are pruned during
/// admission so finished resource keys do not accumulate indefinitely.
pub(crate) struct EffectArbiter {
    global: Arc<RwLock<()>>,
    dispatch_slots: Arc<Semaphore>,
    resources: Mutex<HashMap<String, Weak<RwLock<()>>>>,
}

impl Default for EffectArbiter {
    fn default() -> Self {
        Self {
            global: Arc::new(RwLock::new(())),
            dispatch_slots: Arc::new(Semaphore::new(MAX_ACTIVE_DISPATCHES)),
            resources: Mutex::new(HashMap::new()),
        }
    }
}

impl EffectArbiter {
    pub(crate) async fn acquire_action(
        &self,
        prepared: &PreparedAction,
    ) -> CoreResult<EffectLease> {
        let footprint = Footprint::from_prepared(prepared)?;
        // A question waits on the person rather than owning a system effect.
        // It must not consume dispatch capacity or delay global compensation.
        if footprint.resources.is_empty() {
            return Ok(EffectLease {
                _resources: Vec::new(),
                _dispatch_slot: None,
                _global: None,
            });
        }
        let dispatch_slot = self
            .dispatch_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| CoreError::Cancelled)?;
        let global = acquire_lock(self.global.clone(), Access::Shared).await;
        let resource_locks = {
            let mut resources = self.resources.lock().map_err(|_| {
                CoreError::ExecutionFailed("Effect resource table is unavailable".into())
            })?;
            resources.retain(|_, lock| lock.strong_count() > 0);
            let mut locks = Vec::with_capacity(footprint.resources.len());
            for key in footprint.resources.keys() {
                let lock = resources
                    .get(key)
                    .and_then(Weak::upgrade)
                    .unwrap_or_else(|| {
                        let owned = Arc::new(RwLock::new(()));
                        resources.insert(key.clone(), Arc::downgrade(&owned));
                        owned
                    });
                locks.push(lock);
            }
            locks
        };
        let mut guards = Vec::with_capacity(resource_locks.len());
        for ((_, access), lock) in footprint.resources.iter().zip(resource_locks) {
            guards.push(acquire_lock(lock, *access).await);
        }
        Ok(EffectLease {
            _resources: guards,
            _dispatch_slot: Some(dispatch_slot),
            _global: Some(global),
        })
    }

    /// Reserve exclusive ownership of the whole execution surface for guarded
    /// compensation. Existing effects settle before Undo; new dispatch waits.
    pub(crate) async fn acquire_exclusive(&self) -> EffectLease {
        EffectLease {
            _resources: Vec::new(),
            _dispatch_slot: None,
            _global: Some(LockGuard::Exclusive {
                _guard: self.global.clone().write_owned().await,
            }),
        }
    }
}

async fn acquire_lock(lock: Arc<RwLock<()>>, access: Access) -> LockGuard {
    match access {
        Access::Shared => LockGuard::Shared {
            _guard: lock.read_owned().await,
        },
        Access::Exclusive => LockGuard::Exclusive {
            _guard: lock.write_owned().await,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::*;
    use crate::contracts::{ActionIntent, Effect, FileIdentity, POLICY_VERSION};
    use crate::domain::{ExpectedOutcome, Provenance};
    use uuid::Uuid;

    fn prepared(action: Action, target: PreparedTarget, effects: &[Effect]) -> PreparedAction {
        PreparedAction {
            intent: ActionIntent {
                schema_version: 2,
                tool_version: 2,
                proposal: crate::domain::ActionProposal {
                    id: Uuid::new_v4(),
                    task_id: Uuid::new_v4(),
                    target_resource: "fixture".into(),
                    expected_outcome: ExpectedOutcome::UserAnswered,
                    action,
                    provenance: Provenance::user(),
                    metadata: BTreeMap::new(),
                },
                input_refs: Default::default(),
            },
            action_digest: "a".repeat(64),
            policy_version: POLICY_VERSION,
            target,
            effects: effects.iter().copied().collect(),
            preview: "fixture".into(),
            prepared_at: chrono::Utc::now(),
        }
    }

    fn browser_proposal(action: Action, tab_id: i32) -> crate::domain::ActionProposal {
        let target = crate::browser_target::BrowserTarget {
            tab_id,
            window_id: 4,
            frame_id: 0,
            document_id: format!("document-{tab_id}"),
            navigation_generation: 7,
            origin: "https://example.com".into(),
            url: "https://example.com/page".into(),
        };
        crate::domain::ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            action,
            expected_outcome: ExpectedOutcome::UserAnswered,
            target_resource: target.origin.clone(),
            provenance: Provenance::user(),
            metadata: BTreeMap::from([(
                "browser_target".into(),
                serde_json::to_string(&target).unwrap(),
            )]),
        }
    }

    fn compile_browser_contract(mut proposal: crate::domain::ActionProposal) -> PreparedAction {
        let compiled = crate::compiler::ActionCompiler
            .compile(
                proposal.clone(),
                &crate::compiler::ExecutorAvailability::default(),
            )
            .expect("registered browser implementation");
        assert_eq!(compiled.candidates.len(), 1);
        crate::verification::bind_required_outcome(&mut proposal).expect("required verifier");
        let prepared =
            PreparedAction::new(&proposal, Default::default()).expect("prepared contract");
        prepared.validate().unwrap();
        let footprint = Footprint::from_prepared(&prepared).expect("execution ownership");
        assert_eq!(
            footprint.resources.get("desktop:foreground"),
            Some(&Access::Exclusive)
        );
        assert_eq!(
            footprint.resources.get("browser:4:7"),
            Some(&Access::Exclusive)
        );
        prepared
    }

    #[test]
    fn browser_operations_have_complete_broker_contracts() {
        use crate::domain::{BrowserTabOperation as Op, BrowserTabState as State};
        for operation in Op::ALL {
            let before = match operation {
                Op::ZoomIn | Op::ResetZoom => State::Zoom {
                    factor: 1.25,
                    default_factor: 1.0,
                },
                Op::Mute | Op::Unmute => State::Muted { muted: false },
                Op::EnterFullscreen => State::Fullscreen { fullscreen: false },
                Op::ExitFullscreen => State::Fullscreen { fullscreen: true },
                Op::ScrollToTop => State::ScrollPosition {
                    scroll_x: 0.0,
                    scroll_y: 800.0,
                },
                Op::Reload | Op::GoBack | Op::GoForward => State::Navigation {
                    navigation_generation: 7,
                },
                Op::CloseTab => State::TabPresence {
                    tab_id: 7,
                    window_id: 4,
                    exists: true,
                },
                Op::PreviousTab | Op::NextTab => State::TabSelection {
                    source_tab_id: 7,
                    destination_tab_id: 8,
                    window_id: 4,
                },
                Op::BookmarkPage => State::Bookmark {
                    url: "https://example.com/page".into(),
                    exists: false,
                },
                Op::ReopenLastClosedTab => State::RestorableTabSession {
                    session_id: "closed-session".into(),
                },
            };
            let mut proposal = browser_proposal(Action::BrowserTabControl { operation }, 7);
            proposal.metadata.insert(
                "browser_tab_control_before".into(),
                serde_json::to_string(&before).unwrap(),
            );
            proposal.metadata.insert(
                "browser_tab_control_after".into(),
                serde_json::to_string(&operation.expected_state(&before).unwrap()).unwrap(),
            );
            let prepared = compile_browser_contract(proposal.clone());
            assert_eq!(
                prepared.effects,
                BTreeSet::from([Effect::ControlApplication])
            );
            assert!(
                crate::compiler::ActionCompiler
                    .compile(
                        proposal,
                        &crate::compiler::ExecutorAvailability {
                            browser_dom: false,
                            ..Default::default()
                        }
                    )
                    .is_err()
            );
        }

        let mut proposal = browser_proposal(
            Action::FindBrowserText {
                query: "billing details".into(),
            },
            7,
        );
        let prepared = compile_browser_contract(proposal.clone());
        assert_eq!(
            prepared.effects,
            BTreeSet::from([Effect::Read, Effect::ControlApplication])
        );
        proposal.target_resource = "https://other.example".into();
        assert!(PreparedAction::new(&proposal, Default::default()).is_err());
    }

    #[tokio::test]
    async fn browser_controls_in_different_tabs_serialize_foreground_effects() {
        let mut first = browser_proposal(
            Action::FindBrowserText {
                query: "first".into(),
            },
            7,
        );
        let mut second = browser_proposal(
            Action::FindBrowserText {
                query: "second".into(),
            },
            8,
        );
        crate::verification::bind_required_outcome(&mut first).unwrap();
        crate::verification::bind_required_outcome(&mut second).unwrap();
        let first = PreparedAction::new(&first, Default::default()).unwrap();
        let second = PreparedAction::new(&second, Default::default()).unwrap();
        let arbiter = EffectArbiter::default();
        let lease = arbiter.acquire_action(&first).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), arbiter.acquire_action(&second))
                .await
                .is_err()
        );
        drop(lease);
        tokio::time::timeout(Duration::from_millis(100), arbiter.acquire_action(&second))
            .await
            .unwrap()
            .unwrap();
    }

    fn write(path: &Path, exists: bool) -> PreparedAction {
        let path = path.to_path_buf();
        prepared(
            Action::WriteFile {
                path: path.clone(),
                content: "body".into(),
                overwrite: exists,
            },
            PreparedTarget::File {
                path,
                before: exists.then(|| FileIdentity {
                    key: "file-id".into(),
                    size: 4,
                    modified: "fixture".into(),
                    directory: false,
                }),
            },
            &[if exists {
                Effect::Modify
            } else {
                Effect::Create
            }],
        )
    }

    fn listing(path: &Path) -> PreparedAction {
        let path = path.to_path_buf();
        prepared(
            Action::ListDirectory {
                path: path.clone(),
                page_size: 16,
                cursor: None,
            },
            PreparedTarget::File {
                path,
                before: Some(FileIdentity {
                    key: "directory-id".into(),
                    size: 0,
                    modified: "fixture".into(),
                    directory: true,
                }),
            },
            &[Effect::Read],
        )
    }

    #[tokio::test]
    async fn native_activation_serializes_the_desktop_across_different_apps() {
        let arbiter = EffectArbiter::default();
        let mut first_target = crate::preparation::tests::target();
        first_target.identifier = "com.example.First".into();
        let mut second_target = first_target.clone();
        second_target.identifier = "com.example.Second".into();
        let first = prepared(
            Action::OpenApplication {
                application: first_target.identifier.clone(),
            },
            PreparedTarget::Application {
                identity: first_target,
            },
            &[Effect::ControlApplication],
        );
        let selector = crate::domain::ElementSelector {
            role: Some("button".into()),
            label: Some("Preferences".into()),
            automation_id: None,
            browser_selector: None,
        };
        let second = prepared(
            Action::ActivateApplicationControl {
                application: second_target.identifier.clone(),
                selector: selector.clone(),
                expected_selector: selector,
                expected_visible: false,
            },
            PreparedTarget::Application {
                identity: second_target,
            },
            &[Effect::ControlApplication],
        );
        let lease = arbiter.acquire_action(&first).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), arbiter.acquire_action(&second))
                .await
                .is_err()
        );
        let directory = tempfile::tempdir().unwrap();
        let independent = write(&directory.path().join("report.txt"), false);
        let independent_lease = tokio::time::timeout(
            Duration::from_millis(100),
            arbiter.acquire_action(&independent),
        )
        .await
        .unwrap()
        .unwrap();
        drop(independent_lease);
        drop(lease);
        tokio::time::timeout(Duration::from_millis(100), arbiter.acquire_action(&second))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn disjoint_file_creations_overlap_but_directory_listing_waits() {
        let directory = PathBuf::from("/work");
        let first = write(&directory.join("a.txt"), false);
        let second = write(&directory.join("b.txt"), false);
        let list = listing(&directory);
        let arbiter = EffectArbiter::default();

        let first_lease = arbiter.acquire_action(&first).await.unwrap();
        let second_lease =
            tokio::time::timeout(Duration::from_millis(100), arbiter.acquire_action(&second))
                .await
                .expect("disjoint file creation should not serialize")
                .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), arbiter.acquire_action(&list),)
                .await
                .is_err()
        );
        drop((first_lease, second_lease));
        tokio::time::timeout(Duration::from_millis(100), arbiter.acquire_action(&list))
            .await
            .expect("listing should proceed after child creation settles")
            .unwrap();
    }

    #[tokio::test]
    async fn same_file_read_waits_for_write_and_disjoint_read_does_not() {
        let directory = PathBuf::from("/work");
        let existing = directory.join("shared.txt");
        let writer = write(&existing, true);
        let reader = prepared(
            Action::ReadFile {
                path: existing.clone(),
                max_bytes: 128,
            },
            PreparedTarget::File {
                path: existing,
                before: Some(FileIdentity {
                    key: "file-id".into(),
                    size: 4,
                    modified: "fixture".into(),
                    directory: false,
                }),
            },
            &[Effect::Read],
        );
        let other_reader = prepared(
            Action::ReadFile {
                path: directory.join("other.txt"),
                max_bytes: 128,
            },
            PreparedTarget::File {
                path: directory.join("other.txt"),
                before: None,
            },
            &[Effect::Read],
        );
        let arbiter = EffectArbiter::default();
        let read_one = arbiter.acquire_action(&reader).await.unwrap();
        let read_two =
            tokio::time::timeout(Duration::from_millis(100), arbiter.acquire_action(&reader))
                .await
                .expect("same-file reads should share ownership")
                .unwrap();
        drop((read_one, read_two));

        let writer_lease = arbiter.acquire_action(&writer).await.unwrap();
        let other_lease = tokio::time::timeout(
            Duration::from_millis(100),
            arbiter.acquire_action(&other_reader),
        )
        .await
        .expect("disjoint resource read should overlap")
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), arbiter.acquire_action(&reader),)
                .await
                .is_err()
        );
        drop((writer_lease, other_lease));
        arbiter.acquire_action(&reader).await.unwrap();
    }

    #[tokio::test]
    async fn aliases_with_the_same_verified_file_identity_share_one_lock() {
        let directory = PathBuf::from("/work");
        let writer_path = directory.join("Shared.txt");
        let alias_path = directory.join("SHARED.txt");
        let writer = write(&writer_path, true);
        let reader = prepared(
            Action::ReadFile {
                path: alias_path.clone(),
                max_bytes: 128,
            },
            PreparedTarget::File {
                path: alias_path,
                before: Some(FileIdentity {
                    key: "file-id".into(),
                    size: 4,
                    modified: "fixture".into(),
                    directory: false,
                }),
            },
            &[Effect::Read],
        );
        let arbiter = EffectArbiter::default();
        let writer_lease = arbiter.acquire_action(&writer).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), arbiter.acquire_action(&reader))
                .await
                .is_err(),
            "a read through a path alias must wait for the same file's writer"
        );
        drop(writer_lease);
        tokio::time::timeout(Duration::from_millis(100), arbiter.acquire_action(&reader))
            .await
            .expect("the alias read should proceed after the writer settles")
            .unwrap();
    }

    #[tokio::test]
    async fn exclusive_compensation_fences_all_action_dispatch() {
        let path = PathBuf::from("/work/a.txt");
        let action = write(&path, true);
        let arbiter = EffectArbiter::default();
        let exclusive = arbiter.acquire_exclusive().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), arbiter.acquire_action(&action),)
                .await
                .is_err()
        );
        drop(exclusive);
        tokio::time::timeout(Duration::from_millis(100), arbiter.acquire_action(&action))
            .await
            .expect("dispatch should resume after exclusive compensation")
            .unwrap();
    }

    #[tokio::test]
    async fn user_question_does_not_hold_dispatch_or_compensation_fences() {
        let arbiter = EffectArbiter::default();
        let question = prepared(
            Action::AskUser {
                question: "Which document?".into(),
            },
            PreparedTarget::User,
            &[],
        );
        let _question_lease = arbiter.acquire_action(&question).await.unwrap();

        tokio::time::timeout(Duration::from_millis(50), arbiter.acquire_exclusive())
            .await
            .expect("a user response wait must not block compensation");

        let mut effect_leases = Vec::new();
        for index in 0..MAX_ACTIVE_DISPATCHES {
            let path = PathBuf::from(format!("/tmp/sage-question-fence-{index}.txt"));
            let read = prepared(
                Action::ReadFile {
                    path: path.clone(),
                    max_bytes: 16,
                },
                PreparedTarget::File { path, before: None },
                &[Effect::Read],
            );
            effect_leases.push(arbiter.acquire_action(&read).await.unwrap());
        }
        assert_eq!(effect_leases.len(), MAX_ACTIVE_DISPATCHES);
    }
}
