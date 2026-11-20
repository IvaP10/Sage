//! A reviewed rule produces a verified file manifest. Its children use the
//! ordinary file broker, independent verification, and Undo journal.
use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    contracts::{Effect, FileIdentity, ResourceScope, Verdict, VerificationRecord},
    directory_relocation::DirectoryId,
    domain::{
        Action, ActionGraph, ActionNode, ActionProposal, ActionStatus, ExpectedOutcome, Provenance,
        Task, TaskStatus,
    },
    download_rename::{self, Rename},
    execution::{
        ExecutionReceipt, RollbackOperation,
        bridge::AdapterBridge,
        files::{MAX_BYTES, PinnedPath},
        io::bounded_read,
    },
    folder_topics::{self as topics, Rule as TopicRule},
    model_configuration::ModelConfiguration,
    observation::{Evidence, Observation},
    resources::ResourceResolver,
    storage::LocalStore,
};

#[cfg(test)]
#[path = "folder_organization_tests.rs"]
pub(crate) mod tests;

pub(crate) const TOOL: &str = "organize_folder";
const ANCHOR: &str = "folder_organization_anchor";
const MEMBER: &str = "folder_organization_member";
const PREVIEW_SOURCE: &str = "folder_organization_preview_source";
const MAX_ENTRIES: usize = 4096;
const MAX_RULES: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionRule {
    pub extension: String,
    pub folder: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub root: PathBuf,
    pub rules: Vec<ExtensionRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topic_rules: Vec<TopicRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downloaded_rename: Option<Rename>,
    pub preview: bool,
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

fn changed() -> CoreError {
    CoreError::ApprovalRejected(
        "The authorized folder, file, or destination changed. Review the organization again."
            .into(),
    )
}

fn stale_preview() -> CoreError {
    CoreError::ApprovalRejected(
        "The folder organization preview no longer matches. Create a fresh preview.".into(),
    )
}

fn valid_extension(extension: &str) -> bool {
    (1..=16).contains(&extension.len())
        && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn valid_folder(folder: &str) -> bool {
    (1..=96).contains(&folder.len())
        && folder.trim() == folder
        && !folder.starts_with('.')
        && folder.chars().all(|character| {
            character.is_alphanumeric() || matches!(character, ' ' | '-' | '_' | '.' | '(' | ')')
        })
}

impl Request {
    pub(crate) fn is_topic_based(&self) -> bool {
        !self.topic_rules.is_empty() || self.downloaded_rename.is_some()
    }

    fn subjects(&self) -> Vec<topics::Subject<'_>> {
        self.topic_rules
            .iter()
            .map(TopicRule::subject)
            .chain(self.downloaded_rename.iter().map(Rename::subject))
            .collect()
    }

    pub(crate) fn validate(&self) -> CoreResult<()> {
        crate::resources::validate_file_path(&self.root)?;
        if self.root.parent().is_none()
            || !self
                .root
                .to_str()
                .is_some_and(|path| path.len() <= 4096 && !path.chars().any(char::is_control))
            || self.rules.len() > MAX_RULES
        {
            return Err(invalid(
                "Choose one local folder and at most 24 extension rules.",
            ));
        }
        let mut extensions = BTreeSet::new();
        let mut spellings = BTreeMap::new();
        for rule in &self.rules {
            if !valid_extension(&rule.extension)
                || !valid_folder(&rule.folder)
                || !extensions.insert(rule.extension.to_ascii_lowercase())
                || spellings
                    .insert(rule.folder.to_lowercase(), &rule.folder)
                    .is_some_and(|previous| previous != &rule.folder)
            {
                return Err(invalid(
                    "Use distinct extensions and consistent names for direct child folders.",
                ));
            }
        }
        if self.topic_rules.len() > topics::MAX_TOPICS
            || (self.is_topic_based() && !self.rules.is_empty())
            || (self.downloaded_rename.is_some() && !self.topic_rules.is_empty())
        {
            return Err(invalid(
                "Choose extension rules or up to six document topics for one folder.",
            ));
        }
        if let Some(rename) = &self.downloaded_rename {
            rename.validate()?;
        }
        let mut subjects = BTreeSet::new();
        for rule in &self.topic_rules {
            let mut extensions = BTreeSet::new();
            if !topics::valid_subject(&rule.topic)
                || !subjects.insert(rule.topic.to_lowercase())
                || !valid_folder(&rule.folder)
                || spellings
                    .insert(rule.folder.to_lowercase(), &rule.folder)
                    .is_some_and(|previous| previous != &rule.folder)
                || rule.extensions.len() > 8
                || rule.extensions.iter().any(|ext| {
                    !valid_extension(ext)
                        || !topics::supported(ext)
                        || !extensions.insert(ext.to_ascii_lowercase())
                })
            {
                return Err(invalid(
                    "Use distinct document topics, supported extensions and consistent direct folder names.",
                ));
            }
        }
        Ok(())
    }

    fn destination(&self, name: &str) -> Option<String> {
        let extension = Path::new(name).extension()?.to_str()?;
        if self.rules.is_empty() {
            return valid_extension(extension).then(|| extension.to_ascii_uppercase());
        }
        self.rules
            .iter()
            .find(|rule| rule.extension.eq_ignore_ascii_case(extension))
            .map(|rule| rule.folder.clone())
    }
}

pub(crate) fn schema() -> Value {
    let root = json!({"type":"string","minLength":2,"maxLength":4096,"description":"Exact absolute local folder."});
    let preview = json!({"type":"boolean","description":"True for a preview or a request that forbids changing files."});
    let extension_rule = json!({
        "type":"object","additionalProperties":false,"required":["extension","folder"],
        "properties":{
            "extension":{"type":"string","minLength":1,"maxLength":16,"pattern":"^[A-Za-z0-9]+$"},
            "folder":{"type":"string","minLength":1,"maxLength":96,"description":"One direct child folder name."}
        }
    });
    json!({"anyOf":[
        {"type":"object","additionalProperties":false,"required":["root","rules","preview"],
            "properties":{
                "root":root,
                "rules":{"type":"array","maxItems":MAX_RULES,"items":extension_rule,
                    "description":"Use [] to group by extension into uppercase folders. Explicit rules affect only listed extensions."},
                "preview":preview
            }
        },
        {"type":"object","additionalProperties":false,"required":["root","rules","topic_rules","preview"],
            "properties":{
                "root":root,
                "rules":{"type":"array","maxItems":0,"items":extension_rule,"description":"Use [] with topic rules."},
                "topic_rules":topics::schema(),
                "preview":preview
            }
        },
        {"type":"object","additionalProperties":false,"required":["root","rules","downloaded_rename","preview"],
            "properties":{
                "root":root,
                "rules":{"type":"array","maxItems":0,"items":extension_rule,"description":"Use [] for a downloaded file rename."},
                "downloaded_rename":download_rename::schema(),
                "preview":preview
            }
        }
    ]})
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectoryStamp {
    key: String,
    identity: DirectoryId,
}

impl DirectoryStamp {
    fn read(path: &Path) -> CoreResult<Self> {
        let pinned = PinnedPath::open_directory(path)?;
        let identity =
            DirectoryId::from_metadata(&pinned.snapshot_metadata()?).ok_or_else(|| {
                invalid("This filesystem does not expose a stable local folder identity.")
            })?;
        Ok(Self {
            key: pinned.current_identity()?,
            identity,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Anchor {
    directory: DirectoryStamp,
    steps: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    browser_session: Option<String>,
}

fn request(proposal: &ActionProposal) -> CoreResult<&Request> {
    let Action::OrganizeFolder { organization } = &proposal.action else {
        return Err(invalid("Expected a folder organization request."));
    };
    organization.validate()?;
    Ok(organization)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScheduleScope {
    organization: Request,
    directory: DirectoryStamp,
}

pub(crate) fn planned_request(plan: Option<&crate::intent::CompiledIntent>) -> Option<&Request> {
    let [step] = plan?.steps.as_slice() else {
        return None;
    };
    match &step.action {
        Action::OrganizeFolder { organization } if !organization.preview => Some(organization),
        _ => None,
    }
}

pub(crate) fn schedule_scope(
    resolver: &ResourceResolver,
    plan: Option<&crate::intent::CompiledIntent>,
    resources: &[ResourceScope],
) -> CoreResult<Option<ScheduleScope>> {
    let Some(organization) = planned_request(plan) else {
        return Ok(None);
    };
    if organization.is_topic_based() {
        return Err(invalid(
            "Document topic organization requires a current review of the exact moves.",
        ));
    }
    organization.validate()?;
    let mut organization = organization.clone();
    organization.root = resolver.validate_scope_root(&organization.root)?;
    if crate::policy::protected_path_reason(&organization.root).is_some()
        || !resources.iter().any(|scope| {
            scope.root == organization.root
                && scope.effects.contains(&Effect::Read)
                && scope.effects.contains(&Effect::Create)
        })
    {
        return Err(CoreError::PermissionRequired(
            "Scheduled organization requires the exact reviewed folder.".into(),
        ));
    }
    let directory = DirectoryStamp::read(&organization.root)?;
    Ok(Some(ScheduleScope {
        organization,
        directory,
    }))
}

pub(crate) fn scheduled_authority(
    store: &LocalStore,
    task: &Task,
    proposal: &ActionProposal,
) -> CoreResult<bool> {
    let Some(id) = task.organization_schedule_id else {
        return Ok(false);
    };
    if !task.background || !task.workflow_run || proposal.task_id != task.id {
        return Err(changed());
    }
    let schedule = store.schedule(id)?.ok_or_else(changed)?;
    let scope = schedule.organization_scope.as_ref().ok_or_else(changed)?;
    if task.conversation_id != Some(schedule.conversation_id)
        || schedule
            .expires_at
            .is_none_or(|expires| expires <= Utc::now())
        || scope.organization != *request(proposal)?
        || scope.directory != anchor(proposal)?.directory
        || !task
            .contract
            .as_ref()
            .is_some_and(|contract| contract.resources == schedule.resources)
    {
        return Err(changed());
    }
    Ok(true)
}

fn anchor(proposal: &ActionProposal) -> CoreResult<Anchor> {
    anchor_from_metadata(&proposal.metadata)
}

fn anchor_from_metadata(metadata: &BTreeMap<String, String>) -> CoreResult<Anchor> {
    let anchor: Anchor = serde_json::from_str(metadata.get(ANCHOR).ok_or_else(changed)?)?;
    if anchor.steps > 31 || anchor.directory.key.is_empty() {
        return Err(changed());
    }
    Ok(anchor)
}

pub(crate) fn uses_download_history(proposal: &ActionProposal) -> bool {
    matches!(&proposal.action, Action::OrganizeFolder { organization } if organization.downloaded_rename.is_some())
}

pub(crate) fn history_session(proposal: &ActionProposal) -> CoreResult<Option<String>> {
    if uses_download_history(proposal) {
        return Ok(Some(anchor(proposal)?.browser_session.ok_or_else(changed)?));
    }
    Ok(None)
}

pub(crate) fn capability_resource(
    request: &Request,
    metadata: &BTreeMap<String, String>,
) -> CoreResult<CapabilityResource> {
    if let Some(rename) = &request.downloaded_rename {
        let session = anchor_from_metadata(metadata)?
            .browser_session
            .ok_or_else(changed)?;
        return download_rename::resource(rename, &request.root, &session);
    }
    Ok(CapabilityResource::File {
        canonical_path: request.root.to_string_lossy().into_owned(),
    })
}

pub(crate) fn review_digest(proposal: &ActionProposal) -> CoreResult<String> {
    crate::conversation_control::hash(&(
        proposal.task_id,
        proposal.id,
        request(proposal)?,
        anchor(proposal)?,
    ))
}

pub(crate) async fn prepare(
    store: &LocalStore,
    adapters: &AdapterBridge,
    task: &Task,
    mut proposal: ActionProposal,
    steps: usize,
) -> CoreResult<ActionProposal> {
    let organization = request(&proposal)?;
    let retained = preview_source(&proposal)?
        .map(|reference| load_preview(store, task, Some(&reference)))
        .transpose()?;
    let root = organization.root.clone();
    let directory = bounded_read(move |_| DirectoryStamp::read(&root)).await?;
    let browser_session = if organization.downloaded_rename.is_some() {
        Some(download_rename::ready_session(adapters).await?)
    } else {
        None
    };
    let anchor = if let Some(retained) = retained {
        if organization.preview
            || *organization != retained.organization
            || directory != retained.anchor.directory
            || browser_session != retained.anchor.browser_session
            || retained.anchor.steps > steps
        {
            return Err(stale_preview());
        }
        retained.anchor
    } else {
        Anchor {
            directory,
            browser_session,
            steps: steps
                .saturating_sub(usize::from(
                    organization.is_topic_based() && !organization.preview,
                ))
                .min(31),
        }
    };
    proposal
        .metadata
        .insert(ANCHOR.into(), serde_json::to_string(&anchor)?);
    Ok(proposal)
}

pub(crate) fn applies_retained_preview(proposal: &ActionProposal) -> bool {
    proposal.metadata.contains_key(PREVIEW_SOURCE)
}

pub(crate) fn is_live_topic_review(proposal: &ActionProposal) -> bool {
    request(proposal).is_ok_and(Request::is_topic_based) && !applies_retained_preview(proposal)
}

pub(crate) fn is_same_run_preview_application(proposal: &ActionProposal) -> bool {
    preview_source(proposal)
        .ok()
        .flatten()
        .is_some_and(|source| source.task_id == proposal.task_id)
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let organization = request(proposal)?;
    if let Some(source) = preview_source(proposal)? {
        return Ok(source.routes);
    }
    let limit = if proposal.metadata.contains_key(ANCHOR) {
        anchor(proposal)?.steps
    } else {
        31
    };
    let mut result = format!("{:?}\n", organization.root);
    if let Some(rename) = &organization.downloaded_rename {
        result.push_str(&format!(
            "Chrome completion time\n{}\nRead .{} documents about {:?} with the selected local model. Review the exact rename to {:?} separately.",
            rename.window.display()?, rename.extension, rename.topic, format!("{}.{}", rename.stem, rename.extension)
        ));
        return Ok(result);
    } else if organization.is_topic_based() {
        for rule in &organization.topic_rules {
            let formats = if rule.extensions.is_empty() {
                "Supported documents".into()
            } else {
                rule.extensions.join(", ")
            };
            result.push_str(&format!(
                "{formats} about {:?} → {}\n",
                rule.topic, rule.folder
            ));
        }
        result.push_str("Read document excerpts with the selected local model. Each proposed move shows its excerpt.");
        return Ok(result);
    } else if organization.rules.is_empty() {
        result.push_str("Group files by extension into folders such as PDF or JPG.\n");
    } else {
        for rule in &organization.rules {
            result.push_str(&format!(".{} → {}\n", rule.extension, rule.folder));
        }
    }
    if organization.preview {
        result.push_str("Preview the proposed file moves.");
    } else {
        result.push_str(&format!("Authorize up to {limit} file moves and folder creations combined. Sage preserves the filenames and skips occupied destinations."));
    }
    Ok(result)
}

pub(crate) fn clear_preparation(proposal: &mut ActionProposal) {
    if matches!(proposal.action, Action::OrganizeFolder { .. }) {
        proposal.metadata.remove(ANCHOR);
        proposal.metadata.remove(PREVIEW_SOURCE);
        proposal.expected_outcome = ExpectedOutcome::ExternalSuccess {
            marker: "awaiting-broker-binding".into(),
        };
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    name: String,
    folder: String,
    identity: FileIdentity,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    renamed_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    downloaded_at: Option<i64>,
}

impl Move {
    fn destination(&self, root: &Path) -> PathBuf {
        root.join(&self.folder)
            .join(self.renamed_to.as_ref().unwrap_or(&self.name))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    folders: BTreeMap<String, Option<DirectoryStamp>>,
    moves: Vec<Move>,
    skipped: u32,
    deferred: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topics: Option<topics::Report>,
}

enum Destination {
    Blocked,
    New,
    Existing { name: String, stamp: DirectoryStamp },
}

fn destination(root: &Path, directory: &Dir, folder: &str) -> CoreResult<Destination> {
    let path = root.join(folder);
    if crate::policy::protected_path_reason(&path).is_some() {
        return Ok(Destination::Blocked);
    }
    match directory.symlink_metadata(folder) {
        Ok(metadata) if metadata.is_dir() => {
            #[cfg(unix)]
            {
                use cap_std::fs::MetadataExt;
                if metadata.dev() != directory.dir_metadata()?.dev() {
                    return Ok(Destination::Blocked);
                }
            }
            let opened = directory.open_dir_nofollow(folder)?;
            let canonical = path.canonicalize()?;
            if canonical.parent() != Some(root)
                || crate::policy::protected_path_reason(&canonical).is_some()
            {
                return Ok(Destination::Blocked);
            }
            let name = canonical
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or_else(changed)?;
            let stamp = DirectoryStamp::read(&canonical)?;
            if DirectoryId::from_metadata(&opened.dir_metadata()?).as_ref() != Some(&stamp.identity)
            {
                return Err(changed());
            }
            Ok(Destination::Existing {
                name: name.into(),
                stamp,
            })
        }
        Ok(_) => Ok(Destination::Blocked),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Destination::New),
        Err(error) => Err(error.into()),
    }
}

fn open_folder(root: &Path, anchor: &Anchor) -> CoreResult<(PinnedPath, Dir)> {
    if DirectoryStamp::read(root)? != anchor.directory {
        return Err(changed());
    }
    let pinned = PinnedPath::open_directory(root)?;
    let directory = pinned.directory_handle()?;
    if DirectoryId::from_metadata(&directory.dir_metadata()?).as_ref()
        != Some(&anchor.directory.identity)
    {
        return Err(changed());
    }
    Ok((pinned, directory))
}

fn folder_files(directory: &Dir, cancelled: &AtomicBool) -> CoreResult<(Vec<String>, u32)> {
    let mut names = Vec::new();
    let mut skipped = 0;
    for (index, entry) in directory.entries()?.enumerate() {
        if cancelled.load(Ordering::Acquire) {
            return Err(CoreError::Cancelled);
        }
        if index >= MAX_ENTRIES {
            return Err(invalid(
                "The selected folder exceeds the 4,096-entry scan limit.",
            ));
        }
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            continue;
        }
        let name = entry
            .file_name()
            .into_string()
            .ok()
            .filter(|name| !name.starts_with('.') && !name.chars().any(char::is_control));
        if let Some(name) = name.filter(|_| kind.is_file()) {
            names.push(name);
        } else {
            skipped += 1;
        }
    }
    names.sort_unstable();
    Ok((names, skipped))
}

fn eligible_file(root: &Path, directory: &Dir, name: &str) -> CoreResult<bool> {
    if crate::policy::protected_path_reason(&root.join(name)).is_some() {
        return Ok(false);
    }
    let metadata = directory.symlink_metadata(name)?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Ok(false);
        }
    }
    Ok(true)
}

fn snapshot_file(
    root: &Path,
    anchor: &Anchor,
    name: String,
    download: Option<&download_rename::Record>,
) -> CoreResult<topics::Candidate> {
    let source = PinnedPath::open(&root.join(&name))?;
    if source.parent_identity()? != anchor.directory.key {
        return Err(changed());
    }
    if let Some(download) = download {
        download.observed_file(&source)?;
    }
    let identity = source
        .snapshot_identity()?
        .filter(|item| !item.directory)
        .ok_or_else(changed)?;
    let sha256 = source.digest(MAX_BYTES)?;
    Ok(topics::Candidate {
        name,
        identity,
        sha256,
    })
}

fn verify_folder(
    root: &Path,
    anchor: &Anchor,
    pinned: &PinnedPath,
    directory: &Dir,
) -> CoreResult<()> {
    pinned.validate_directory_handle(directory)?;
    if DirectoryStamp::read(root)? != anchor.directory {
        return Err(changed());
    }
    Ok(())
}

async fn inventory(
    request: &Request,
    anchor: &Anchor,
    downloads: Option<Vec<download_rename::Record>>,
) -> CoreResult<topics::Inventory> {
    let request = request.clone();
    let anchor = anchor.clone();
    bounded_read(move |cancelled| {
        let root = &request.root;
        let (pinned, directory) = open_folder(root, &anchor)?;
        let mut inventory = topics::Inventory {
            files: Vec::new(),
            unavailable: 0,
            deferred: 0,
            downloads: Vec::new(),
        };
        if let Some(downloads) = downloads {
            if request.downloaded_rename.is_none() {
                return Err(changed());
            }
            for record in &downloads {
                if cancelled.load(Ordering::Acquire) {
                    return Err(CoreError::Cancelled);
                }
                let name = record
                    .path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(changed)?;
                if !eligible_file(root, &directory, name)? {
                    return Err(download_rename::changed());
                }
                inventory
                    .files
                    .push(snapshot_file(root, &anchor, name.into(), Some(record))?);
            }
            inventory.downloads = downloads;
            verify_folder(root, &anchor, &pinned, &directory)?;
            return Ok(inventory);
        }
        if request.downloaded_rename.is_some() {
            return Err(changed());
        }
        let (names, _) = folder_files(&directory, cancelled)?;
        for name in names {
            if cancelled.load(Ordering::Acquire) {
                return Err(CoreError::Cancelled);
            }
            if !request.topic_rules.iter().any(|rule| rule.applies(&name)) {
                continue;
            }
            if !eligible_file(root, &directory, &name)? {
                inventory.unavailable += 1;
            } else if inventory.files.len() == topics::MAX_CANDIDATES {
                inventory.deferred += 1;
            } else {
                inventory
                    .files
                    .push(snapshot_file(root, &anchor, name, None)?);
            }
        }
        verify_folder(root, &anchor, &pinned, &directory)?;
        Ok(inventory)
    })
    .await
}

fn scan(
    request: &Request,
    anchor: &Anchor,
    topic_content: Option<&(topics::Inventory, topics::Report)>,
    cancelled: &AtomicBool,
) -> CoreResult<Plan> {
    if let Some(rename) = &request.downloaded_rename {
        let (inventory, report) = topic_content.ok_or_else(changed)?;
        return scan_downloaded_rename(&request.root, anchor, rename, inventory, report);
    }
    let root = &request.root;
    let (pinned, directory) = open_folder(root, anchor)?;
    let (names, skipped) = folder_files(&directory, cancelled)?;
    let (deferred, unavailable, topic_report) = if let Some((inventory, report)) = topic_content {
        if !request.is_topic_based() || topics::check_inventory(inventory, report).is_err() {
            return Err(stale_preview());
        }
        (
            inventory.deferred,
            inventory.unavailable,
            Some(report.clone()),
        )
    } else {
        if request.is_topic_based() {
            return Err(changed());
        }
        (0, 0, None)
    };
    let mut destinations = BTreeMap::new();
    let mut plan = Plan {
        folders: BTreeMap::new(),
        moves: Vec::new(),
        skipped: skipped + unavailable,
        deferred,
        topics: topic_report,
    };
    let mut steps = 0;
    for name in names {
        if cancelled.load(Ordering::Acquire) {
            return Err(CoreError::Cancelled);
        }
        let folder = if let Some(report) = &plan.topics {
            let Some(found) = report.matches.get(&name) else {
                continue;
            };
            found
                .topic
                .checked_sub(1)
                .and_then(|index| request.topic_rules.get(index))
                .filter(|rule| rule.applies(&name))
                .ok_or_else(changed)?
                .folder
                .clone()
        } else {
            let Some(folder) = request.destination(&name) else {
                plan.skipped += 1;
                continue;
            };
            folder
        };
        if !destinations.contains_key(&folder) {
            destinations.insert(folder.clone(), destination(root, &directory, &folder)?);
        }
        let (folder, existing) = match &destinations[&folder] {
            Destination::Blocked => {
                plan.skipped += 1;
                continue;
            }
            Destination::Existing {
                name: actual,
                stamp,
            } => {
                let target = directory.open_dir_nofollow(actual)?;
                if DirectoryId::from_metadata(&target.dir_metadata()?).as_ref()
                    != Some(&stamp.identity)
                {
                    return Err(changed());
                }
                match target.symlink_metadata(&name) {
                    Ok(_) => {
                        plan.skipped += 1;
                        continue;
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                (actual.clone(), Some(stamp.clone()))
            }
            Destination::New => (folder, None),
        };
        if !eligible_file(root, &directory, &name)? {
            plan.skipped += 1;
            continue;
        }
        let step_cost = 1 + usize::from(existing.is_none() && !plan.folders.contains_key(&folder));
        if steps + step_cost > anchor.steps {
            plan.deferred += 1;
            continue;
        }
        let snapshot = snapshot_file(root, anchor, name, None)?;
        if let Some((inventory, _)) = topic_content
            && !inventory.files.contains(&snapshot)
        {
            return Err(changed());
        }
        plan.folders.insert(folder.clone(), existing);
        plan.moves.push(Move {
            name: snapshot.name,
            folder,
            identity: snapshot.identity,
            sha256: snapshot.sha256,
            renamed_to: None,
            downloaded_at: None,
        });
        steps += step_cost;
    }
    verify_folder(root, anchor, &pinned, &directory)?;
    Ok(plan)
}

fn scan_downloaded_rename(
    root: &Path,
    anchor: &Anchor,
    rename: &Rename,
    inventory: &topics::Inventory,
    report: &topics::Report,
) -> CoreResult<Plan> {
    topics::check_inventory(inventory, report).map_err(|_| download_rename::changed())?;
    let (pinned, directory) = open_folder(root, anchor)?;
    let mut plan = Plan {
        folders: BTreeMap::new(),
        moves: Vec::new(),
        skipped: 0,
        deferred: 0,
        topics: Some(report.clone()),
    };
    // A single matching document must be established over the complete scope.
    if report.matches.len() == 1
        && report.unreadable == 0
        && report.unavailable == 0
        && anchor.steps > 0
        && inventory.deferred == 0
    {
        let (name, _) = report.matches.first_key_value().ok_or_else(changed)?;
        let record = inventory
            .downloads
            .iter()
            .find(|record| record.path == root.join(name))
            .ok_or_else(changed)?;
        let target = rename.filename(&record.path)?;
        if !eligible_file(root, &directory, name)?
            || crate::policy::protected_path_reason(&root.join(&target)).is_some()
        {
            return Err(download_rename::changed());
        }
        let file = snapshot_file(root, anchor, name.clone(), Some(record))?;
        if !inventory.files.contains(&file) {
            return Err(download_rename::changed());
        }
        if target != *name {
            if PinnedPath::open(&root.join(&target))?.exists() {
                return Err(invalid(
                    "The new name already exists in this folder. Choose another name.",
                ));
            }
            plan.moves.push(Move {
                name: file.name,
                identity: file.identity,
                sha256: file.sha256,
                folder: String::new(),
                renamed_to: Some(target),
                downloaded_at: Some(record.finished_at_unix_ms),
            });
        }
    }
    verify_folder(root, anchor, &pinned, &directory)?;
    Ok(plan)
}

pub(crate) async fn execute(
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
    models: Option<&ModelConfiguration>,
    adapters: Option<&AdapterBridge>,
) -> CoreResult<ExecutionReceipt> {
    let request = request(proposal)?.clone();
    if grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.resource != capability_resource(&request, &proposal.metadata)?
        || grant.operations
            != BTreeSet::from([CapabilityOperation::Read, CapabilityOperation::Observe])
        || grant.expires_at <= Utc::now()
        || grant.revoked
    {
        return Err(CoreError::CapabilityRejected(
            "The folder organization grant has changed.".into(),
        ));
    }
    let anchor = anchor(proposal)?;
    let source = preview_source(proposal)?;
    let expiry = grant.expires_at;
    let history_lease = request.downloaded_rename.as_ref().map(|_| grant.id);
    let topic_content = if request.is_topic_based() {
        let lease = if source.is_none() {
            Some(topics::local_model(models).await?)
        } else {
            None
        };
        let downloads = if let Some(rename) = &request.downloaded_rename {
            Some(
                download_rename::read(
                    adapters.ok_or_else(download_rename::unavailable)?,
                    rename,
                    &request.root,
                    anchor.browser_session.as_deref().ok_or_else(changed)?,
                    grant,
                )
                .await?,
            )
        } else {
            None
        };
        let inventory = inventory(&request, &anchor, downloads).await?;
        let report = if let Some(lease) = lease {
            topics::analyze(
                &lease,
                proposal.task_id,
                &request.root,
                &anchor.directory.key,
                &request.subjects(),
                &inventory,
                expiry,
            )
            .await?
        } else {
            source
                .as_ref()
                .and_then(|source| source.topics.clone())
                .ok_or_else(stale_preview)?
        };
        Some((inventory, report))
    } else {
        if source
            .as_ref()
            .is_some_and(|source| source.topics.is_some())
        {
            return Err(stale_preview());
        }
        None
    };
    let plan = bounded_read(move |cancelled| {
        let plan = scan(&request, &anchor, topic_content.as_ref(), cancelled)?;
        if let Some(source) = source
            && crate::conversation_control::hash(&plan)? != source.plan_digest
        {
            return Err(stale_preview());
        }
        if expiry <= Utc::now() {
            return Err(CoreError::CapabilityRejected(
                "The folder organization grant expired.".into(),
            ));
        }
        Ok(plan)
    })
    .await?;
    let output = if let Some(lease) = history_lease {
        json!({"plan":plan, "download_read_lease":lease})
    } else {
        serde_json::to_value(&plan)?
    };
    Ok(ExecutionReceipt {
        executor: "folder-organization".into(),
        summary: format!("Reviewed {} proposed file moves.", plan.moves.len()),
        transient_data: output,
        rollback: None,
    })
}

pub(crate) fn output<'a>(proposal: &ActionProposal, receipt: &'a ExecutionReceipt) -> &'a Value {
    if uses_download_history(proposal) {
        &receipt.transient_data["plan"]
    } else {
        &receipt.transient_data
    }
}

pub(crate) async fn observe(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    adapters: Option<&AdapterBridge>,
) -> CoreResult<Evidence> {
    let request = request(proposal)?.clone();
    let anchor = anchor(proposal)?;
    if receipt.executor != "folder-organization" {
        return Err(changed());
    }
    let plan: Plan = serde_json::from_value(output(proposal, receipt).clone())?;
    let topic_content = if let Some(report) = plan.topics.clone() {
        let downloads = if let Some(rename) = &request.downloaded_rename {
            let lease: Uuid =
                serde_json::from_value(receipt.transient_data["download_read_lease"].clone())?;
            Some(
                download_rename::observe(
                    adapters.ok_or_else(download_rename::unavailable)?,
                    rename,
                    &request.root,
                    anchor.browser_session.as_deref().ok_or_else(changed)?,
                    lease,
                )
                .await?,
            )
        } else {
            None
        };
        let inventory = inventory(&request, &anchor, downloads).await?;
        topics::verify(
            &request.root,
            &anchor.directory.key,
            &request.subjects(),
            &inventory,
            &report,
        )
        .await?;
        Some((inventory, report))
    } else {
        None
    };
    let fresh =
        bounded_read(move |cancelled| scan(&request, &anchor, topic_content.as_ref(), cancelled))
            .await?;
    if plan != fresh {
        return Err(changed());
    }
    let plan_digest = crate::conversation_control::hash(&fresh)?;
    if preview_source(proposal)?.is_some_and(|source| source.plan_digest != plan_digest) {
        return Err(stale_preview());
    }
    Ok(Evidence::FolderOrganization {
        review_digest: review_digest(proposal)?,
        plan_digest,
    })
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if let Action::CreateFolder { path } = &proposal.action
        && is_member(proposal)
    {
        let directory = PinnedPath::open_directory(path)?;
        let identity = directory.current_identity()?;
        let parent = directory.parent_identity()?;
        if proposal.metadata.get("file_parent_identity") != Some(&parent)
            || !receipt.rollback.as_ref().is_some_and(|plan| plan.action_id == proposal.id
                && matches!(plan.operations.as_slice(), [RollbackOperation::RemoveCreatedFolder { identity: created, path: target }]
                    if created == &identity && Path::new(target) == path))
        {
            return Err(changed());
        }
    }
    if !matches!(proposal.action, Action::OrganizeFolder { .. }) {
        return Ok(());
    }
    let plan: Plan = serde_json::from_value(output(proposal, receipt).clone())?;
    let plan_digest = crate::conversation_control::hash(&plan)?;
    let expected = review_digest(proposal)?;
    if !observation.evidence.iter().any(|evidence| {
        matches!(evidence,
        Evidence::FolderOrganization { review_digest, plan_digest: plan }
            if review_digest == &expected && plan == &plan_digest)
    }) {
        return Err(changed());
    }
    Ok(())
}

pub(crate) fn validate_admission(graph: &ActionGraph, task: &Task) -> CoreResult<()> {
    if graph.nodes.iter().any(|node| is_member(&node.proposal)) {
        return Err(invalid("Only Core can emit reviewed folder operations."));
    }
    if graph
        .nodes
        .iter()
        .any(|node| applies_retained_preview(&node.proposal))
        || crate::folder_organization_request::applies_preview(&task.request)
    {
        return Err(invalid(
            "A retained folder preview must be applied from its conversation.",
        ));
    }
    if graph
        .nodes
        .iter()
        .any(|node| matches!(node.proposal.action, Action::OrganizeFolder { .. }))
        && (graph.nodes.len() != 1 || !task.actions.is_empty())
    {
        return Err(invalid(
            "Folder organization starts with one reviewed folder.",
        ));
    }
    if crate::folder_organization_request::wants_preview(&task.request)
        && graph.nodes.iter().any(|node| {
            matches!(&node.proposal.action,
            Action::OrganizeFolder { organization } if !organization.preview)
        })
    {
        return Err(invalid("This request authorizes a preview only."));
    }
    if task.background
        && graph
            .nodes
            .iter()
            .any(|node| is_live_topic_review(&node.proposal))
    {
        return Err(invalid(
            "Document topic organization requires a current review of the exact moves.",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    review: Uuid,
}

pub(crate) fn is_member(proposal: &ActionProposal) -> bool {
    proposal.metadata.contains_key(MEMBER)
}

fn verified_plan<'a>(
    store: &LocalStore,
    task: &'a Task,
    review: Uuid,
) -> CoreResult<(&'a ActionProposal, Plan)> {
    let proposal = task
        .actions
        .get(&review)
        .filter(|state| state.status == ActionStatus::Succeeded && task.action_is_current(review))
        .map(|state| &state.proposal)
        .ok_or_else(changed)?;
    let mut results = task.tool_results.iter().filter(|result| {
        result.action_id == review
            && result.tool == TOOL
            && result.verdict == Verdict::Confirmed
            && result.label.scope_id == task.id
    });
    let result = results
        .next()
        .filter(|_| results.next().is_none())
        .ok_or_else(changed)?;
    if proposal.id != review || proposal.task_id != task.id {
        return Err(changed());
    }
    let plan: Plan = serde_json::from_value(result.output.clone())?;
    let expected_review = review_digest(proposal)?;
    let expected_plan = crate::conversation_control::hash(&plan)?;
    let action_digest = crate::policy::approval_digest(proposal)?;
    let record: Option<String> = store.with_connection(|db| {
        Ok(db.query_row(
            "SELECT verification_json FROM action_journal WHERE run_id=?1 AND action_id=?2 AND state='confirmed'
              AND action_digest=?3 AND NOT EXISTS(SELECT 1 FROM retired_task_data WHERE task_id=?1)",
            params![task.id.to_string(), review.to_string(), action_digest],
            |row| row.get(0),
        ).optional()?.flatten())
    })?;
    let record: VerificationRecord = serde_json::from_str(&record.ok_or_else(changed)?)?;
    if record.run_id != task.id
        || record.action_id != review
        || record.action_digest != action_digest
        || record.verdict != Verdict::Confirmed
        || !record.evidence.iter().any(|evidence| {
            matches!(evidence,
            Evidence::FolderOrganization { review_digest, plan_digest }
                if review_digest == &expected_review && plan_digest == &expected_plan)
        })
    {
        return Err(changed());
    }
    Ok((proposal, plan))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewReference {
    task_id: Uuid,
    action_id: Uuid,
    plan_digest: String,
    routes: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topics: Option<topics::Report>,
}

impl PreviewReference {
    fn from_plan(proposal: &ActionProposal, plan: &Plan) -> CoreResult<Self> {
        Ok(Self {
            task_id: proposal.task_id,
            action_id: proposal.id,
            plan_digest: crate::conversation_control::hash(plan)?,
            routes: routes(request(proposal)?, plan),
            topics: plan.topics.clone(),
        })
    }
}

fn preview_source(proposal: &ActionProposal) -> CoreResult<Option<PreviewReference>> {
    proposal
        .metadata
        .get(PREVIEW_SOURCE)
        .map(|source| serde_json::from_str(source).map_err(Into::into))
        .transpose()
}

struct RetainedPreview {
    reference: PreviewReference,
    organization: Request,
    anchor: Anchor,
}

fn load_preview(
    store: &LocalStore,
    task: &Task,
    bound: Option<&PreviewReference>,
) -> CoreResult<RetainedPreview> {
    let conversation_id = task.conversation_id.ok_or_else(stale_preview)?;
    if let Some(reference) = bound
        && reference.task_id == task.id
    {
        return checked_preview(store, task, reference.action_id, true, bound);
    }
    let row: Option<(String, String)> = store.with_connection(|db| {
        Ok(db.query_row(
            "SELECT t.task_json,a.id FROM conversation_tasks c
             JOIN conversations v ON v.id=c.conversation_id
             JOIN tasks t ON t.id=c.task_id JOIN actions a ON a.task_id=t.id
             WHERE c.conversation_id=?1 AND t.id!=?2 AND t.created_at<=?3 AND v.archived=0
               AND (?4 IS NULL OR t.id=?4) AND (?5 IS NULL OR a.id=?5)
               AND t.status='succeeded' AND a.kind='organize_folder' AND a.status='succeeded'
               AND json_extract(a.action_json,'$.proposal.action.organization.preview')=1
               AND NOT EXISTS(SELECT 1 FROM retired_task_data r WHERE r.task_id=t.id)
               AND NOT EXISTS(SELECT 1 FROM excluded_context_messages e WHERE e.message_id=c.message_id)
             ORDER BY t.created_at DESC,t.id DESC,a.id DESC LIMIT 1",
            params![
                conversation_id.to_string(), task.id.to_string(), task.created_at.to_rfc3339(),
                bound.map(|source| source.task_id.to_string()),
                bound.map(|source| source.action_id.to_string()),
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?)
    })?;
    let (task_json, action_id) = row.ok_or_else(|| {
        if bound.is_some() {
            stale_preview()
        } else {
            invalid("Create a folder organization preview in this conversation first.")
        }
    })?;
    let source: Task = serde_json::from_str(&task_json)?;
    let action_id = action_id.parse().map_err(|_| stale_preview())?;
    if source.id == task.id
        || source.conversation_id != Some(conversation_id)
        || source.status != TaskStatus::Succeeded
    {
        return Err(stale_preview());
    }
    checked_preview(store, &source, action_id, false, bound)
}

fn checked_preview(
    store: &LocalStore,
    source: &Task,
    action_id: Uuid,
    same_run: bool,
    bound: Option<&PreviewReference>,
) -> CoreResult<RetainedPreview> {
    let (proposal, plan) = verified_plan(store, source, action_id)?;
    let mut organization = request(proposal)?.clone();
    if organization.preview == same_run
        || (same_run && !organization.is_topic_based())
        || organization.is_topic_based() != plan.topics.is_some()
        || applies_retained_preview(proposal)
        || !store.approved_proposal(proposal)?
    {
        return Err(stale_preview());
    }
    organization.preview = false;
    if plan.moves.is_empty() {
        return Err(invalid(
            "The latest folder organization preview has no moves to apply.",
        ));
    }
    let reference = PreviewReference::from_plan(proposal, &plan)?;
    if bound.is_some_and(|bound| bound != &reference) {
        return Err(stale_preview());
    }
    Ok(RetainedPreview {
        reference,
        organization,
        anchor: anchor(proposal)?,
    })
}

pub(crate) fn apply_preview(store: &LocalStore, task: &Task) -> CoreResult<ActionGraph> {
    let preview = load_preview(store, task, None)?;
    replay_graph(task, preview.organization, preview.reference)
}

fn replay_graph(
    task: &Task,
    organization: Request,
    source: PreviewReference,
) -> CoreResult<ActionGraph> {
    let depends_on = (source.task_id == task.id)
        .then_some(source.action_id)
        .into_iter()
        .collect();
    Ok(ActionGraph {
        goal: "Apply the reviewed folder preview".into(),
        nodes: vec![ActionNode {
            proposal: ActionProposal {
                id: Uuid::new_v4(),
                task_id: task.id,
                action: Action::OrganizeFolder { organization },
                expected_outcome: ExpectedOutcome::ExternalSuccess {
                    marker: "awaiting-broker-binding".into(),
                },
                target_resource: "broker-resolved".into(),
                provenance: Provenance::user(),
                metadata: BTreeMap::from([(
                    PREVIEW_SOURCE.into(),
                    serde_json::to_string(&source)?,
                )]),
            },
            depends_on,
        }],
    })
}

fn require_preview_visible(
    store: &LocalStore,
    task: &Task,
    proposal: &ActionProposal,
) -> CoreResult<()> {
    let Some(source) = preview_source(proposal)? else {
        return Ok(());
    };
    let current = if source.task_id == task.id {
        task.action_is_current(source.action_id)
            && task
                .actions
                .get(&source.action_id)
                .is_some_and(|state| state.status == ActionStatus::Succeeded)
    } else {
        store.skill_source_visible(
            source.task_id,
            task.conversation_id.ok_or_else(stale_preview)?,
        )?
    };
    if !current {
        return Err(stale_preview());
    }
    Ok(())
}

fn routes(request: &Request, plan: &Plan) -> String {
    let mut text = format!(
        "Preview for {:?}\n{} proposed moves.",
        request.root,
        plan.moves.len()
    );
    for item in &plan.moves {
        text.push_str(&format!(
            "\n- {:?} → {:?}",
            item.name,
            item.destination(Path::new(""))
        ));
        if let Some(time) = item
            .downloaded_at
            .and_then(chrono::DateTime::<Utc>::from_timestamp_millis)
        {
            text.push_str(&format!(
                "\n  Chrome finished {}",
                time.with_timezone(&chrono::Local)
                    .format("%d %b %Y %H:%M:%S %:z")
            ));
        }
        if let Some(found) = plan
            .topics
            .as_ref()
            .and_then(|report| report.matches.get(&item.name))
        {
            text.push_str(&format!(
                "\n  {} · {:?}",
                found.excerpt.location, found.excerpt.text
            ));
        }
    }
    text
}

pub(crate) enum Next {
    Append(ActionGraph),
    Finish(crate::finalization::Finish),
}

pub(crate) fn next(store: &LocalStore, task: &Task) -> CoreResult<Option<Next>> {
    let Some((id, _)) = task
        .current_actions()
        .filter(|(_, state)| {
            matches!(state.proposal.action, Action::OrganizeFolder { .. })
                && state.status == ActionStatus::Succeeded
        })
        .max_by_key(|(_, state)| applies_retained_preview(&state.proposal))
    else {
        return Ok(None);
    };
    let (proposal, plan) = verified_plan(store, task, *id)?;
    let request = request(proposal)?;
    let has_members = task
        .current_actions()
        .any(|(_, state)| is_member(&state.proposal));
    if !request.preview && !has_members && !plan.moves.is_empty() {
        if is_live_topic_review(proposal) {
            if task
                .current_actions()
                .any(|(_, state)| applies_retained_preview(&state.proposal))
            {
                return Ok(None);
            }
            return Ok(Some(Next::Append(replay_graph(
                task,
                request.clone(),
                PreviewReference::from_plan(proposal, &plan)?,
            )?)));
        }
        require_preview_visible(store, task, proposal)?;
        return Ok(Some(Next::Append(children(
            task, proposal, request, &plan,
        )?)));
    }
    if !task.is_complete() {
        return Ok(None);
    }
    if let Some(rename) = &request.downloaded_rename {
        return Ok(Some(Next::Finish(finish_downloaded_rename(
            request, rename, &plan,
        )?)));
    }
    let count = plan.moves.len();
    let mut answer = if request.preview {
        routes(request, &plan)
    } else if count == 0 {
        "No eligible files were moved.".into()
    } else {
        let unit = if count == 1 { "file" } else { "files" };
        format!("Moved and verified {count} {unit} in {:?}.", request.root)
    };
    if plan.skipped != 0 {
        answer.push_str(&format!(
            " {} entries did not match the rules or could not be moved safely.",
            plan.skipped
        ));
    }
    if plan.deferred != 0 {
        answer.push_str(&format!(
            " {} eligible files exceed this run's limit.",
            plan.deferred
        ));
    }
    if let Some(report) = &plan.topics {
        answer.push_str(&format!(
            " Examined excerpts from {} candidate documents.",
            report.inspected
        ));
        if report.unreadable != 0 {
            answer.push_str(&format!(
                " {} candidates had no readable excerpts.",
                report.unreadable
            ));
        }
    }
    if request.preview && count != 0 {
        answer.push_str("\n\nSay “Apply this preview” to review these moves for approval.");
    }
    let incomplete_topics = plan.topics.as_ref().is_some_and(|report| {
        report.unreadable > 0 || report.unavailable > 0 || report.matches.len() > count
    });
    let finish = if !request.preview && (plan.deferred != 0 || incomplete_topics) {
        crate::finalization::Finish::Incomplete(answer)
    } else {
        crate::finalization::Finish::Answer(answer)
    };
    Ok(Some(Next::Finish(finish)))
}

fn finish_downloaded_rename(
    request: &Request,
    rename: &Rename,
    plan: &Plan,
) -> CoreResult<crate::finalization::Finish> {
    use crate::finalization::Finish;
    let report = plan.topics.as_ref().ok_or_else(changed)?;
    if report.unreadable > 0 || report.unavailable > 0 {
        return Ok(Finish::Incomplete("Some candidate documents had no readable excerpts. A unique match needs a complete search.".into()));
    }
    if report.matches.is_empty() {
        return Ok(Finish::Incomplete("The search found zero readable Chrome downloads about the requested topic in that time range.".into()));
    }
    if report.matches.len() > 1 {
        let names = report
            .matches
            .keys()
            .map(|name| format!("{name:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(Finish::Incomplete(format!(
            "Several Chrome downloads match this topic. Choose one file.\n{names}"
        )));
    }
    if let [item] = plan.moves.as_slice() {
        return Ok(Finish::Answer(if request.preview {
            format!(
                "{}\n\nSay “Apply this preview” to review this rename for approval.",
                routes(request, plan)
            )
        } else {
            format!(
                "Renamed {:?} to {:?}.",
                item.name,
                item.destination(Path::new(""))
            )
        }));
    }
    let name = report.matches.keys().next().ok_or_else(changed)?;
    if rename.filename(Path::new(name))? == *name {
        Ok(Finish::Answer(format!(
            "{name:?} already has the requested name."
        )))
    } else {
        Ok(Finish::Incomplete(
            "The verified rename exceeds the run's action budget.".into(),
        ))
    }
}

fn children(
    task: &Task,
    review: &ActionProposal,
    request: &Request,
    plan: &Plan,
) -> CoreResult<ActionGraph> {
    let mut actions = plan
        .folders
        .iter()
        .filter(|(_, stamp)| stamp.is_none())
        .map(|(folder, _)| Action::CreateFolder {
            path: request.root.join(folder),
        })
        .collect::<Vec<_>>();
    actions.extend(plan.moves.iter().map(|item| Action::MoveFile {
        source: request.root.join(&item.name),
        destination: item.destination(&request.root),
    }));
    if actions.len() > anchor(review)?.steps {
        return Err(changed());
    }
    let encoded = serde_json::to_string(&Member { review: review.id })?;
    let mut previous = review.id;
    let nodes = actions
        .into_iter()
        .map(|action| {
            let id = Uuid::new_v4();
            let depends_on = BTreeSet::from([previous]);
            previous = id;
            ActionNode {
                proposal: ActionProposal {
                    id,
                    task_id: task.id,
                    action,
                    expected_outcome: ExpectedOutcome::ExternalSuccess {
                        marker: "awaiting-broker-binding".into(),
                    },
                    target_resource: "broker-resolved".into(),
                    provenance: Provenance::user(),
                    metadata: BTreeMap::from([(MEMBER.into(), encoded.clone())]),
                },
                depends_on,
            }
        })
        .collect();
    Ok(ActionGraph {
        goal: "Organize the reviewed folder".into(),
        nodes,
    })
}

fn matches_creation(
    store: &LocalStore,
    task: &Task,
    parent: Uuid,
    path: &Path,
    stamp: &DirectoryStamp,
) -> CoreResult<bool> {
    for (_, state) in task.current_actions().filter(|(_, state)| {
        state.status == ActionStatus::Succeeded
            && matches!(&state.proposal.action, Action::CreateFolder { path: created } if created == path)
    }) {
        let member: Member = serde_json::from_str(state.proposal.metadata.get(MEMBER).ok_or_else(changed)?)?;
        if member.review != parent {
            continue;
        }
        if let Some(plan) = store.rollback_for_action(task.id, state.proposal.id)?
            && matches!(plan.operations.as_slice(), [RollbackOperation::RemoveCreatedFolder { identity, path: created }]
                if identity == &stamp.key && Path::new(created) == path)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A child can consume only the exact authority recorded by its verified
/// parent in the same run. The normal MoveFile grant and preconditions remain.
pub(crate) async fn authorize_member(
    store: &LocalStore,
    task: &Task,
    proposal: &ActionProposal,
) -> CoreResult<bool> {
    let Some(encoded) = proposal.metadata.get(MEMBER) else {
        return Ok(false);
    };
    let member: Member = serde_json::from_str(encoded)?;
    if proposal.task_id != task.id
        || !task.action_is_current(proposal.id)
        || task.current_actions().any(|(id, state)| {
            *id != proposal.id
                && state.proposal.action == proposal.action
                && is_member(&state.proposal)
        })
    {
        return Err(changed());
    }
    let (review, plan) = verified_plan(store, task, member.review)?;
    require_preview_visible(store, task, review)?;
    let request = request(review)?;
    let anchor = anchor(review)?;
    if request.preview
        || is_live_topic_review(review)
        || (!store.approved_proposal(review)? && !scheduled_authority(store, task, review)?)
    {
        return Err(changed());
    }
    let store = store.clone();
    let task = task.clone();
    let proposal = proposal.clone();
    let request = request.clone();
    bounded_read(move |_| {
        let root = &request.root;
        if DirectoryStamp::read(root)? != anchor.directory {
            return Err(changed());
        }
        match &proposal.action {
            Action::CreateFolder { path } => {
                if path.parent() != Some(root.as_path())
                    || path
                        .file_name()
                        .and_then(|leaf| leaf.to_str())
                        .and_then(|name| plan.folders.get(name))
                        != Some(&None)
                    || proposal.metadata.get("file_parent_identity") != Some(&anchor.directory.key)
                    || PinnedPath::open(path)?.exists()
                {
                    return Err(changed());
                }
            }
            Action::MoveFile {
                source,
                destination,
            } => {
                let item = plan
                    .moves
                    .iter()
                    .find(|item| {
                        root.join(&item.name) == *source && item.destination(root) == *destination
                    })
                    .ok_or_else(changed)?;
                let prepared: Option<FileIdentity> = serde_json::from_str(
                    proposal
                        .metadata
                        .get("file_source_precondition")
                        .ok_or_else(changed)?,
                )?;
                if prepared.as_ref() != Some(&item.identity)
                    || proposal.metadata.get("file_sha256") != Some(&item.sha256)
                    || proposal.metadata.get("file_source_parent_identity")
                        != Some(&anchor.directory.key)
                {
                    return Err(changed());
                }
                let parent = destination.parent().ok_or_else(changed)?;
                let stamp = DirectoryStamp::read(parent)?;
                let authorized = if item.renamed_to.is_some() {
                    parent == root && stamp == anchor.directory
                } else {
                    match plan.folders.get(&item.folder).ok_or_else(changed)? {
                        Some(expected) => expected == &stamp,
                        None => matches_creation(&store, &task, member.review, parent, &stamp)?,
                    }
                };
                if !authorized
                    || proposal.metadata.get("file_parent_identity") != Some(&stamp.key)
                    || PinnedPath::open(destination)?.exists()
                {
                    return Err(changed());
                }
            }
            _ => return Err(changed()),
        }
        Ok(true)
    })
    .await
}
