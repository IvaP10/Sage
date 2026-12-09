//! Recover the exact previously observed directory after its path disappears.
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use cap_fs_ext::DirExt;
use cap_std::fs::{Dir, Metadata};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    contracts::{Effect, Verdict, VerificationRecord},
    domain::{Action, ActionProposal, ActionStatus, ExpectedOutcome, Task},
    execution::{files::PinnedPath, io::bounded_read},
    local_item_open::{self, ItemStamp},
    observation::Evidence,
    resources::ResourceResolver,
    storage::LocalStore,
};

pub(crate) const REVIEW: &str = "directory_relocation_review";
const MAX_ENTRIES: usize = 8192;
const MAX_DEPTH: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectoryId {
    device: u64,
    inode: u64,
    created_seconds: u64,
    created_nanos: u32,
}

impl DirectoryId {
    pub(crate) fn from_metadata(metadata: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            if !metadata.is_dir() || metadata.ino() == 0 {
                return None;
            }
            let created = metadata
                .created()
                .ok()?
                .into_std()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?;
            Some(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                created_seconds: created.as_secs(),
                created_nanos: created.subsec_nanos(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            None
        }
    }

    pub(crate) fn matches_stamp(&self, stamp: &ItemStamp) -> bool {
        self.inode > 0
            && self.created_nanos < 1_000_000_000
            && stamp.matches_directory_id(self.device, self.inode)
    }

    fn read(path: &Path) -> CoreResult<Option<Self>> {
        let pinned = PinnedPath::open_directory(path)?;
        Ok(Self::from_metadata(&pinned.snapshot_metadata()?))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    task_id: Uuid,
    action_id: Uuid,
    path: PathBuf,
    identity: DirectoryId,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Review {
    source: Source,
    root: PathBuf,
    root_identity: DirectoryId,
    destination: PathBuf,
}

fn changed() -> CoreError {
    CoreError::ApprovalRejected(
        "The previous folder evidence or its new location changed. Review a fresh request.".into(),
    )
}

fn review(proposal: &ActionProposal) -> CoreResult<Option<Review>> {
    let Some(encoded) = proposal.metadata.get(REVIEW) else {
        return Ok(None);
    };
    let review: Review = serde_json::from_str(encoded)?;
    if !matches!(&proposal.action, Action::OpenLocalItem { path, .. } if path == &review.destination)
        || review.source.task_id == proposal.task_id
        || !review.destination.starts_with(&review.root)
        || review.source.path == review.destination
    {
        return Err(changed());
    }
    Ok(Some(review))
}

pub(crate) fn previous_path(proposal: &ActionProposal) -> CoreResult<Option<PathBuf>> {
    Ok(review(proposal)?.map(|review| review.source.path))
}

fn retained_source(store: &LocalStore, task: &Task, path: &Path) -> CoreResult<Option<Source>> {
    let (Some(conversation), Some(path_text)) = (task.conversation_id, path.to_str()) else {
        return Ok(None);
    };
    let row: Option<(String, String)> = store.with_connection(|db| {
        Ok(db
            .query_row(
                "SELECT t.task_json, j.verification_json
         FROM conversation_tasks c JOIN conversations v ON v.id=c.conversation_id
         JOIN tasks t ON t.id=c.task_id JOIN actions a ON a.task_id=t.id
         JOIN action_journal j ON j.run_id=t.id AND j.action_id=a.id
         WHERE c.conversation_id=?1 AND t.id!=?2 AND t.created_at<=?3 AND v.archived=0
           AND t.status='succeeded' AND a.kind='open_local_item' AND a.status='succeeded'
           AND json_extract(a.action_json,'$.proposal.action.path')=?4
           AND j.state='confirmed' AND j.verification_json IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM retired_task_data r WHERE r.task_id=t.id)
           AND NOT EXISTS(SELECT 1 FROM excluded_context_messages e WHERE e.message_id=c.message_id)
         ORDER BY t.created_at DESC,t.id DESC,a.id DESC LIMIT 1",
                params![
                    conversation.to_string(),
                    task.id.to_string(),
                    task.created_at.to_rfc3339(),
                    path_text
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    })?;
    let Some((task_json, evidence_json)) = row else {
        return Ok(None);
    };
    let source: Task = serde_json::from_str(&task_json)?;
    let verification: VerificationRecord = serde_json::from_str(&evidence_json)?;
    let action_id = verification.action_id;
    let Some(state) = source.actions.get(&action_id) else {
        return Err(changed());
    };
    let proposal = &state.proposal;
    let review = local_item_open::Review::from_proposal(proposal)?;
    let Some(identity) = review.directory_id else {
        return Ok(None);
    };
    let ExpectedOutcome::OpenedLocalItem {
        review_digest,
        path_sha256,
    } = &proposal.expected_outcome
    else {
        return Err(changed());
    };
    if verification.run_id != source.id
        || verification.verdict != Verdict::Confirmed
        || verification.action_digest != crate::policy::approval_digest(proposal)?
        || verification.expected != proposal.expected_outcome
        || state.status != ActionStatus::Succeeded
        || !source.action_is_current(action_id)
        || review.path != path
        || !matches!(verification.evidence.as_slice(),
            [Evidence::OpenedLocalItem { review_digest: digest, path_sha256: path, process_id }]
            if digest == review_digest && path == path_sha256 && *process_id > 0)
    {
        return Err(changed());
    }
    Ok(Some(Source {
        task_id: source.id,
        action_id,
        path: review.path,
        identity,
    }))
}

fn is_missing(error: &CoreError) -> bool {
    matches!(error, CoreError::Io(error) if error.kind() == ErrorKind::NotFound)
}

fn require_missing(path: &Path) -> CoreResult<()> {
    match PinnedPath::open(path) {
        Ok(pinned) if pinned.snapshot_identity()?.is_none() => Ok(()),
        Err(error) if is_missing(&error) => Ok(()),
        Ok(_) => Err(changed()),
        Err(error) => Err(error),
    }
}

fn read_scope(task: &Task) -> CoreResult<&crate::contracts::RunContract> {
    let contract = task.contract.as_ref().ok_or_else(|| {
        CoreError::PermissionRequired("Authorize a folder to search for the moved item.".into())
    })?;
    contract.validate(task.id)?;
    Ok(contract)
}

pub(crate) async fn prepare_open(
    store: &LocalStore,
    resolver: &ResourceResolver,
    task: &Task,
    mut proposal: ActionProposal,
) -> CoreResult<ActionProposal> {
    let (first_probe, preparation) = (proposal.clone(), resolver.clone());
    match bounded_read(move |_| preparation.prepare_proposal(&first_probe)).await {
        Err(error) if is_missing(&error) => {
            if !locate(store, resolver, task, &mut proposal).await? {
                return Err(error);
            }
            let resolver = resolver.clone();
            bounded_read(move |_| resolver.prepare_proposal(&proposal)).await
        }
        result => result,
    }
}

async fn locate(
    store: &LocalStore,
    resolver: &ResourceResolver,
    task: &Task,
    proposal: &mut ActionProposal,
) -> CoreResult<bool> {
    let Action::OpenLocalItem { path, .. } = &proposal.action else {
        return Ok(false);
    };
    // A typed current-run file result must retain its own exact identity.
    if crate::plan_bindings::binds_operand(proposal, "/path")
        || proposal.metadata.contains_key(REVIEW)
        || crate::pdf_assembly_request::verified_source(task)
            .is_some_and(|(source, _)| source.path == *path)
        || crate::browser_download::followup_source(task).is_some_and(|source| source.path == *path)
    {
        return Ok(false);
    }
    let (store, resolver, task, path) =
        (store.clone(), resolver.clone(), task.clone(), path.clone());
    let Some(recovered) = bounded_read(move |cancelled| {
        let Some(source) = retained_source(&store, &task, &path)? else {
            return Ok(None);
        };
        require_missing(&path)?;
        let contract = read_scope(&task)?;
        let roots = contract
            .resources
            .iter()
            .filter(|scope| scope.effects.contains(&Effect::Read))
            .map(|scope| scope.root.as_path())
            .collect::<Vec<_>>();
        if roots.is_empty() {
            return Err(CoreError::PermissionRequired(
                "Authorize the folders Sage should search for the moved directory.".into(),
            ));
        }
        let review = search(&resolver, &roots, source, cancelled)?;
        contract.validate(task.id)?;
        Ok(Some(review))
    })
    .await?
    else {
        return Ok(false);
    };
    let Action::OpenLocalItem { path, .. } = &mut proposal.action else {
        unreachable!()
    };
    *path = recovered.destination.clone();
    proposal.target_resource = crate::resources::target_resource(&proposal.action);
    proposal
        .metadata
        .insert(REVIEW.into(), serde_json::to_string(&recovered)?);
    Ok(true)
}

pub(crate) fn require_review_identity(
    proposal: &ActionProposal,
    item: &local_item_open::Review,
) -> CoreResult<()> {
    if let Some(review) = review(proposal)?
        && item.directory_id.as_ref() != Some(&review.source.identity)
    {
        return Err(changed());
    }
    Ok(())
}

pub(crate) async fn refresh(
    store: &LocalStore,
    resolver: &ResourceResolver,
    task: &Task,
    proposal: &ActionProposal,
) -> CoreResult<()> {
    let Some(review) = review(proposal)? else {
        return Ok(());
    };
    let (store, resolver, task) = (store.clone(), resolver.clone(), task.clone());
    bounded_read(move |_| {
        let contract = read_scope(&task)?;
        if !contract
            .resources
            .iter()
            .any(|scope| scope.effects.contains(&Effect::Read) && scope.root == review.root)
            || !resolver.allows_relocation_path(&review.root)
            || !resolver.allows_relocation_path(&review.destination)
            || retained_source(&store, &task, &review.source.path)?.as_ref() != Some(&review.source)
        {
            return Err(changed());
        }
        require_missing(&review.source.path)?;
        if DirectoryId::read(&review.root)?.as_ref() != Some(&review.root_identity)
            || DirectoryId::read(&review.destination)?.as_ref() != Some(&review.source.identity)
        {
            return Err(changed());
        }
        contract.validate(task.id)
    })
    .await
}

fn search(
    resolver: &ResourceResolver,
    roots: &[&Path],
    source: Source,
    cancelled: &AtomicBool,
) -> CoreResult<Review> {
    let mut scan = Scan {
        resolver,
        identity: &source.identity,
        cancelled,
        entries: 0,
        incomplete: false,
    };
    for &root in roots {
        scan.check_budget()?;
        if !resolver.allows_relocation_path(root) {
            continue;
        }
        let pinned = match PinnedPath::open_directory(root) {
            Ok(pinned) => pinned,
            Err(_) => {
                scan.incomplete = true;
                continue;
            }
        };
        let directory = pinned.directory_handle()?;
        let Some(root_identity) = DirectoryId::from_metadata(&directory.dir_metadata()?) else {
            scan.incomplete = true;
            continue;
        };
        if root_identity.device != source.identity.device {
            continue;
        }
        if let Some(destination) = scan.visit(&directory, root, 0)? {
            pinned.validate_directory_handle(&directory)?;
            if DirectoryId::read(&destination)?.as_ref() != Some(&source.identity)
                || !resolver.allows_relocation_path(&destination)
            {
                return Err(changed());
            }
            require_missing(&source.path)?;
            return Ok(Review {
                source,
                root: root.into(),
                root_identity,
                destination,
            });
        }
        pinned.validate_directory_handle(&directory)?;
    }
    let detail = if scan.incomplete {
        "The authorized folders were only partly searchable. Authorize a narrower folder containing the project."
    } else {
        "The previously verified directory was not found in the authorized folders."
    };
    Err(CoreError::VerificationFailed(detail.into()))
}

struct Scan<'a> {
    resolver: &'a ResourceResolver,
    identity: &'a DirectoryId,
    cancelled: &'a AtomicBool,
    entries: usize,
    incomplete: bool,
}

impl Scan<'_> {
    fn check_budget(&self) -> CoreResult<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(CoreError::Cancelled);
        }
        if self.entries > MAX_ENTRIES {
            return Err(CoreError::Timeout(
                "The directory search exceeded its entry budget. Authorize a narrower folder."
                    .into(),
            ));
        }
        Ok(())
    }

    fn visit(&mut self, directory: &Dir, path: &Path, depth: usize) -> CoreResult<Option<PathBuf>> {
        self.check_budget()?;
        let metadata = directory.dir_metadata()?;
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            if metadata.dev() != self.identity.device {
                return Ok(None);
            }
        }
        if DirectoryId::from_metadata(&metadata).as_ref() == Some(self.identity) {
            local_item_open::validate_input(path, None)?;
            return Ok(Some(path.into()));
        }
        if depth == MAX_DEPTH {
            self.incomplete = true;
            return Ok(None);
        }
        let entries = match directory.entries() {
            Ok(entries) => entries,
            Err(_) => {
                self.incomplete = true;
                return Ok(None);
            }
        };
        for entry in entries {
            self.entries += 1;
            self.check_budget()?;
            let Ok(entry) = entry else {
                self.incomplete = true;
                continue;
            };
            let name = entry.file_name();
            let child = path.join(&name);
            if !self.resolver.allows_relocation_path(&child) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                self.incomplete = true;
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let Ok(handle) = directory.open_dir_nofollow(&name) else {
                self.incomplete = true;
                continue;
            };
            if let Some(found) = self.visit(&handle, &child, depth + 1)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }
}
