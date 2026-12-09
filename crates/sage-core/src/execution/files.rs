//! Directory-handle anchored I/O. No final-component symlinks, no parent path
//! re-resolution after preparation, exclusive staging, bounded reads.
use crate::capability::CapabilityGrant;
use crate::domain::{Action, ActionProposal};
use crate::{CoreError, CoreResult};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    io::{Read, Write},
    path::{Component, Path},
    sync::Mutex,
};
use uuid::Uuid;
use zeroize::Zeroizing;

pub(crate) const MAX_BYTES: u64 = 16 * 1024 * 1024;

use crate::contracts::FileIdentity as Identity;

fn identity(metadata: cap_std::fs::Metadata) -> CoreResult<Identity> {
    #[cfg(unix)]
    use cap_std::fs::MetadataExt;
    #[cfg(unix)]
    let key = {
        if metadata.is_file() && metadata.nlink() != 1 {
            return Err(CoreError::PolicyDenied(
                "Multiply linked files are unavailable to agent tools".into(),
            ));
        }
        format!("{}:{}", metadata.dev(), metadata.ino())
    };
    #[cfg(not(unix))]
    let key = return Err(CoreError::ExecutorUnavailable(
        "File identity is unsupported".into(),
    ));
    Ok(Identity {
        key,
        size: metadata.len(),
        modified: format!("{:?}", metadata.modified()?),
        directory: metadata.is_dir(),
    })
}

pub struct PinnedPath {
    parent: Dir,
    leaf: OsString,
    before: Option<Identity>,
}

pub(crate) enum StreamWriteInput {
    Chunk(Zeroizing<Vec<u8>>),
    Finish,
}

pub(crate) enum StreamReadOutput {
    Chunk(Zeroizing<Vec<u8>>),
    Finish,
}

impl PinnedPath {
    pub(crate) fn open_directory(path: &Path) -> CoreResult<Self> {
        let pinned = if path.is_absolute() && path.parent().is_none() {
            crate::resources::validate_file_path(path)?;
            let parent = Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
            let before = Some(identity(parent.dir_metadata()?)?);
            Self {
                parent,
                leaf: OsString::from("."),
                before,
            }
        } else {
            Self::open(path)?
        };
        if !pinned.is_directory() {
            return Err(CoreError::InvalidAction(
                "Select a directory to list".into(),
            ));
        }
        Ok(pinned)
    }

    pub(crate) fn directory_handle(&self) -> CoreResult<Dir> {
        self.revalidate()?;
        let directory = self.parent.open_dir_nofollow(&self.leaf)?;
        crate::local_only::files::check_handle(&directory)?;
        self.validate_directory_handle(&directory)?;
        Ok(directory)
    }

    pub(crate) fn validate_directory_handle(&self, directory: &Dir) -> CoreResult<Identity> {
        self.revalidate()?;
        let observed = identity(directory.dir_metadata()?)?;
        if !observed.directory || Some(&observed) != self.before.as_ref() {
            return Err(CoreError::VerificationFailed(
                "Directory changed during inspection; start its listing again".into(),
            ));
        }
        Ok(observed)
    }

    pub fn open(path: &Path) -> CoreResult<Self> {
        crate::resources::validate_file_path(path)?;
        crate::local_only::files::check(path)?;
        let parent_path = path
            .parent()
            .ok_or_else(|| CoreError::InvalidAction("Path has no parent".into()))?;
        let root = parent_path
            .ancestors()
            .last()
            .ok_or_else(|| CoreError::InvalidAction("Path has no root".into()))?;
        if !path.is_absolute() {
            return Err(CoreError::InvalidAction("Expected an absolute path".into()));
        }
        let mut parent = Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
        for component in parent_path.components() {
            match component {
                Component::Normal(name) => {
                    parent = parent.open_dir_nofollow(name)?;
                    crate::local_only::files::check_handle(&parent)?;
                }
                Component::RootDir | Component::Prefix(_) => {}
                _ => {
                    return Err(CoreError::PolicyDenied(
                        "Relative components are prohibited".into(),
                    ));
                }
            }
        }
        let leaf = path
            .file_name()
            .ok_or_else(|| CoreError::InvalidAction("Missing filename".into()))?
            .to_owned();
        let mut pinned = Self {
            parent,
            leaf,
            before: None,
        };
        pinned.before = pinned.current()?;
        Ok(pinned)
    }

    fn current(&self) -> CoreResult<Option<Identity>> {
        self.current_metadata()?.map(identity).transpose()
    }

    fn current_metadata(&self) -> CoreResult<Option<cap_std::fs::Metadata>> {
        match self.parent.symlink_metadata(&self.leaf) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !(metadata.is_file() || metadata.is_dir()) {
                    return Err(CoreError::PolicyDenied(
                        "Symlinks and special files are unavailable".into(),
                    ));
                }
                Ok(Some(metadata))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn exists(&self) -> bool {
        self.before.is_some()
    }
    pub fn is_directory(&self) -> bool {
        self.before
            .as_ref()
            .is_some_and(|identity| identity.directory)
    }
    pub fn current_identity(&self) -> CoreResult<String> {
        self.current()?
            .map(|identity| identity.key)
            .ok_or_else(|| CoreError::VerificationFailed("File identity is missing".into()))
    }
    pub(crate) fn snapshot_identity(&self) -> CoreResult<Option<Identity>> {
        self.revalidate()?;
        Ok(self.before.clone())
    }
    pub(crate) fn snapshot_metadata(&self) -> CoreResult<cap_std::fs::Metadata> {
        let metadata = self
            .current_metadata()?
            .ok_or_else(|| CoreError::VerificationFailed("File metadata is missing".into()))?;
        if self.before.as_ref() != Some(&identity(metadata.clone())?) {
            return Err(CoreError::ApprovalRejected(
                "File target changed after preparation".into(),
            ));
        }
        Ok(metadata)
    }
    pub(crate) fn parent_identity(&self) -> CoreResult<String> {
        Ok(identity(self.parent.dir_metadata()?)?.key)
    }
    pub(crate) fn require_empty_directory(&self) -> CoreResult<()> {
        self.revalidate()?;
        let directory = self.parent.open_dir_nofollow(&self.leaf)?;
        crate::local_only::files::check_handle(&directory)?;
        if directory.entries()?.next().transpose()?.is_some() {
            return Err(CoreError::ApprovalRejected(
                "Undo refused: folder contains files".into(),
            ));
        }
        self.revalidate()
    }
    pub fn remove_verified(&self, expected: &str) -> CoreResult<()> {
        self.remove_verified_bounded(expected, MAX_BYTES)
    }

    pub(crate) fn remove_verified_bounded(&self, expected: &str, limit: u64) -> CoreResult<()> {
        if self.digest(limit)? != expected {
            return Err(CoreError::ApprovalRejected(
                "Undo refused: file content changed".into(),
            ));
        }
        self.revalidate()?;
        self.parent.remove_file(&self.leaf)?;
        self.parent.try_clone()?.into_std_file().sync_all()?;
        Ok(())
    }

    /// Atomically move the pinned regular file to an absent pinned destination.
    /// The platform primitive must provide exclusive destination creation;
    /// ordinary rename is deliberately not used because it can replace data.
    pub(crate) fn rename_no_replace_to(&self, destination: &Self) -> CoreResult<()> {
        if self
            .before
            .as_ref()
            .is_none_or(|identity| identity.directory)
        {
            return Err(CoreError::InvalidAction(
                "Move source must be an existing regular file".into(),
            ));
        }
        if destination.before.is_some() {
            return Err(CoreError::ApprovalRejected(
                "Move destination must be absent".into(),
            ));
        }
        self.revalidate()?;
        destination.revalidate()?;
        let expected_source = self.before.as_ref().ok_or_else(|| {
            CoreError::InvalidAction("Move source must be an existing regular file".into())
        })?;
        rename_exclusive(
            &self.parent,
            &self.leaf,
            &destination.parent,
            &destination.leaf,
            expected_source,
        )?;
        self.parent.try_clone()?.into_std_file().sync_all()?;
        destination.parent.try_clone()?.into_std_file().sync_all()?;
        Ok(())
    }
    pub fn remove_empty_verified(&self, expected: &str) -> CoreResult<()> {
        if self.current_identity()? != expected {
            return Err(CoreError::ApprovalRejected(
                "Undo refused: folder identity changed".into(),
            ));
        }
        self.revalidate()?;
        self.parent.remove_dir(&self.leaf)?;
        self.parent.try_clone()?.into_std_file().sync_all()?;
        Ok(())
    }

    fn revalidate(&self) -> CoreResult<()> {
        crate::local_only::files::check_handle(&self.parent)?;
        if self.current()? != self.before {
            return Err(CoreError::ApprovalRejected(
                "File target changed after preparation".into(),
            ));
        }
        Ok(())
    }

    pub fn read(&self, limit: u64) -> CoreResult<Vec<u8>> {
        self.revalidate()?;
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let file = self.parent.open_with(&self.leaf, &options)?;
        crate::local_only::files::check_handle(&file)?;
        if !file.metadata()?.is_file() {
            return Err(CoreError::PolicyDenied(
                "Only regular files can be read".into(),
            ));
        }
        if Some(identity(file.metadata()?)?) != self.before {
            return Err(CoreError::ApprovalRejected("Read target changed".into()));
        }
        let mut bytes = Vec::new();
        file.take(limit.min(MAX_BYTES) + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit.min(MAX_BYTES) {
            return Err(CoreError::ExecutionFailed(
                "File exceeds its authorized read limit".into(),
            ));
        }
        self.revalidate()?;
        Ok(bytes)
    }

    /// Open the exact pinned regular file without following links or consuming its bytes.
    pub(crate) fn bounded_read_handle(&self, limit: u64) -> CoreResult<std::fs::File> {
        self.revalidate()?;
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        }
        let file = self.parent.open_with(&self.leaf, &options)?;
        crate::local_only::files::check_handle(&file)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > limit || Some(identity(metadata)?) != self.before {
            return Err(CoreError::ApprovalRejected("The pinned read target changed or exceeds its bound".into()));
        }
        self.revalidate()?;
        Ok(file.into_std())
    }

    pub(crate) fn native_transfer_copy_from(&self, mut source: std::fs::File, bytes: u64, expected: &str, control: &sage_companion::TransferControl) -> CoreResult<()> {
        use std::io::{Seek, SeekFrom};
        if control.stop_requested() { return Err(CoreError::Cancelled); }
        self.revalidate()?;
        if self.exists() || bytes > sage_companion::MAX_FILE_BYTES {
            return Err(CoreError::ApprovalRejected("Choose a new filename for the sharing copy".into()));
        }
        let staging_leaf = OsString::from(format!(".sage-share-{}",Uuid::new_v4()));
        let result = (|| {
            let mut options=OpenOptions::new();options.read(true).write(true).create_new(true).follow(FollowSymlinks::No);
            #[cfg(unix)]
            {use cap_std::fs::OpenOptionsExt;options.mode(0o600);}
            let mut file=self.parent.open_with(&staging_leaf,&options)?;
            source.seek(SeekFrom::Start(0))?;
            let mut buffer=Zeroizing::new(vec![0;64*1024]);let mut size=0_u64;let mut hash=Sha256::new();
            loop {if control.stop_requested(){return Err(CoreError::Cancelled);}let count=source.read(&mut buffer)?;if count==0{break;}
                size=size.checked_add(count as u64).filter(|size|*size<=bytes).ok_or_else(||CoreError::VerificationFailed("Received file changed during export".into()))?;
                file.write_all(&buffer[..count])?;hash.update(&buffer[..count]);}
            if size!=bytes || format!("{:x}",hash.finalize())!=expected {return Err(CoreError::VerificationFailed("Received file changed during export".into()));}
            file.sync_all()?;
            if control.stop_requested(){return Err(CoreError::Cancelled);}
            let before=identity(file.metadata()?)?;
            let staging=Self{parent:self.parent.try_clone()?,leaf:staging_leaf.clone(),before:Some(before.clone())};
            staging.rename_no_replace_to(self)?;
            let destination=Self{parent:self.parent.try_clone()?,leaf:self.leaf.clone(),before:Some(before)};
            let mut readback=destination.bounded_read_handle(sage_companion::MAX_FILE_BYTES)?;
            let mut actual=Sha256::new();let mut count=0_u64;
            loop{if control.stop_requested(){return Err(CoreError::Cancelled);}let length=readback.read(&mut buffer)?;if length==0{break;}
                count=count.checked_add(length as u64).filter(|size|*size<=bytes).ok_or_else(||CoreError::VerificationFailed("Saved copy could not be verified".into()))?;
                actual.update(&buffer[..length]);}
            if count!=bytes || format!("{:x}",actual.finalize())!=expected {return Err(CoreError::VerificationFailed("Saved copy could not be verified".into()));}
            destination.revalidate()?;
            Ok(())
        })();
        let _=self.parent.remove_file(&staging_leaf);
        result
    }

    /// Read a pinned regular file into a one-item-bounded async channel. The
    /// caller must run this blocking operation on Sage's bounded file lane.
    pub(crate) fn read_stream(
        &self,
        limit: u64,
        maximum_item_bytes: u64,
        sender: tokio::sync::mpsc::Sender<StreamReadOutput>,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> CoreResult<(String, u64)> {
        let limit = limit.min(MAX_BYTES);
        if limit == 0 || maximum_item_bytes == 0 {
            return Err(CoreError::InvalidAction(
                "Streamed file read requires positive total and per-item byte limits".into(),
            ));
        }
        self.revalidate()?;
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let mut file = self.parent.open_with(&self.leaf, &options)?;
        crate::local_only::files::check_handle(&file)?;
        let before = identity(file.metadata()?)?;
        if before.directory || Some(&before) != self.before.as_ref() {
            return Err(CoreError::ApprovalRejected(
                "Read target changed before streaming".into(),
            ));
        }
        if before.size > limit {
            return Err(CoreError::ExecutionFailed(
                "File exceeds its authorized stream read limit".into(),
            ));
        }

        let mut buffer = Zeroizing::new([0u8; 64 * 1024]);
        let chunk_limit = maximum_item_bytes.min(buffer.len() as u64) as usize;
        let mut digest = Sha256::new();
        let mut total = 0u64;
        loop {
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                return Err(CoreError::Cancelled);
            }
            let count = file.read(&mut buffer[..chunk_limit])?;
            if count == 0 {
                break;
            }
            let next_total = total
                .checked_add(count as u64)
                .filter(|value| *value <= limit)
                .ok_or_else(|| {
                    CoreError::ExecutionFailed(
                        "File grew beyond its authorized stream read limit".into(),
                    )
                })?;
            digest.update(&buffer[..count]);
            sender
                .blocking_send(StreamReadOutput::Chunk(Zeroizing::new(
                    buffer[..count].to_vec(),
                )))
                .map_err(|_| CoreError::Cancelled)?;
            total = next_total;
        }
        if identity(file.metadata()?)? != before {
            return Err(CoreError::ApprovalRejected(
                "Read target changed while streaming".into(),
            ));
        }
        self.revalidate()?;
        sender
            .blocking_send(StreamReadOutput::Finish)
            .map_err(|_| CoreError::Cancelled)?;
        Ok((format!("{:x}", digest.finalize()), total))
    }

    pub fn digest(&self, limit: u64) -> CoreResult<String> {
        self.digest_with_size(limit).map(|(digest, _)| digest)
    }

    pub fn digest_with_size(&self, limit: u64) -> CoreResult<(String, u64)> {
        self.digest_with_size_until(limit, || false)
    }

    pub(crate) fn digest_with_size_until(
        &self,
        limit: u64,
        cancelled: impl Fn() -> bool,
    ) -> CoreResult<(String, u64)> {
        self.revalidate()?;
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        }
        let mut file = self.parent.open_with(&self.leaf, &options)?;
        crate::local_only::files::check_handle(&file)?;
        if !file.metadata()?.is_file()
            || Some(identity(file.metadata()?)?) != self.before
            || file.metadata()?.len() > limit
        {
            return Err(CoreError::PolicyDenied(
                "Asset identity or size is invalid".into(),
            ));
        }
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 65536];
        let mut total = 0u64;
        loop {
            if cancelled() {
                return Err(CoreError::Cancelled);
            }
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            total = total.saturating_add(count as u64);
            if total > limit {
                return Err(CoreError::PolicyDenied(
                    "Asset grew beyond its limit".into(),
                ));
            }
            hash.update(&buffer[..count]);
        }
        if Some(identity(file.metadata()?)?) != self.before {
            return Err(CoreError::ApprovalRejected(
                "Asset changed while hashing".into(),
            ));
        }
        self.revalidate()?;
        Ok((format!("{:x}", hash.finalize()), total))
    }

    pub fn write(&self, content: &[u8], overwrite: bool) -> CoreResult<()> {
        self.write_bytes_staged(content, MAX_BYTES, overwrite, None, |_| Ok(()))
    }

    pub(crate) fn write_verified_new<R>(
        &self,
        content: &[u8],
        limit: u64,
        cancelled: &std::sync::atomic::AtomicBool,
        before_publish: impl FnOnce(&Identity) -> CoreResult<R>,
    ) -> CoreResult<(Identity, R)> {
        self.write_bytes_staged(content, limit, false, Some(cancelled), |staged| {
            let identity = identity(staged.metadata()?)?;
            let prepared = before_publish(&identity)?;
            Ok((identity, prepared))
        })
    }

    fn write_bytes_staged<R>(
        &self,
        content: &[u8],
        limit: u64,
        overwrite: bool,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
        before_publish: impl FnOnce(&cap_std::fs::File) -> CoreResult<R>,
    ) -> CoreResult<R> {
        self.revalidate()?;
        if content.len() as u64 > limit {
            return Err(CoreError::InvalidAction("File exceeds write budget".into()));
        }
        if self.before.is_some() && !overwrite {
            return Err(CoreError::ExecutionFailed(
                "Destination already exists".into(),
            ));
        }
        if self.before.as_ref().is_some_and(|i| i.directory) {
            return Err(CoreError::PolicyDenied("Cannot replace a directory".into()));
        }
        let temporary = OsString::from(format!(".sage-{}.tmp", Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let result = (|| {
            let mut file = self.parent.open_with(&temporary, &options)?;
            let check_cancelled = || {
                if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                    return Err(CoreError::Cancelled);
                }
                Ok(())
            };
            for chunk in content.chunks(64 * 1024) {
                check_cancelled()?;
                file.write_all(chunk)?;
            }
            file.sync_all()?;
            self.revalidate()?;
            check_cancelled()?;
            let prepared = before_publish(&file)?;
            check_cancelled()?;
            self.publish_temporary(&temporary, overwrite)?;
            Ok(prepared)
        })();
        if result.is_err() {
            let _ = self.parent.remove_file(&temporary);
        }
        result
    }

    pub(crate) fn write_stream<R>(
        &self,
        mut receiver: tokio::sync::mpsc::Receiver<StreamWriteInput>,
        limit: u64,
        overwrite: bool,
        cancelled: &std::sync::atomic::AtomicBool,
        before_publish: impl FnOnce(&str, u64) -> CoreResult<R>,
    ) -> CoreResult<(String, u64, R)> {
        self.revalidate()?;
        if limit == 0 || limit > MAX_BYTES {
            return Err(CoreError::InvalidAction(
                "Streamed file write exceeds its authorized byte bound".into(),
            ));
        }
        if self.before.is_some() && !overwrite {
            return Err(CoreError::ExecutionFailed(
                "Destination already exists".into(),
            ));
        }
        if self
            .before
            .as_ref()
            .is_some_and(|identity| identity.directory)
        {
            return Err(CoreError::PolicyDenied("Cannot replace a directory".into()));
        }

        let temporary = OsString::from(format!(".sage-{}.tmp", Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        let result = (|| {
            let mut file = self.parent.open_with(&temporary, &options)?;
            let mut buffer = Zeroizing::new([0u8; 64 * 1024]);
            let mut digest = Sha256::new();
            let mut total_bytes = 0u64;
            let mut current = Zeroizing::new(Vec::new());
            let mut current_offset = 0usize;
            let mut finished = false;
            loop {
                if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(CoreError::Cancelled);
                }
                if current_offset == current.len() && !finished {
                    match receiver.blocking_recv() {
                        Some(StreamWriteInput::Chunk(chunk)) => {
                            current = chunk;
                            current_offset = 0;
                        }
                        Some(StreamWriteInput::Finish) => finished = true,
                        None => {
                            return Err(CoreError::VerificationFailed(
                                "Streamed file input closed before its explicit end".into(),
                            ));
                        }
                    }
                }
                if finished && current_offset == current.len() {
                    break;
                }
                let count = if current_offset < current.len() {
                    let count = (current.len() - current_offset).min(buffer.len());
                    buffer[..count]
                        .copy_from_slice(&current[current_offset..current_offset + count]);
                    current_offset += count;
                    count
                } else {
                    0
                };
                let next_total = total_bytes.checked_add(count as u64).ok_or_else(|| {
                    CoreError::InvalidAction("Streamed file size overflowed".into())
                })?;
                if next_total > limit {
                    return Err(CoreError::InvalidAction(
                        "Streamed file exceeds its authorized byte bound".into(),
                    ));
                }
                file.write_all(&buffer[..count])?;
                digest.update(&buffer[..count]);
                total_bytes = next_total;
            }
            file.sync_all()?;
            self.revalidate()?;
            let stream_sha256 = format!("{:x}", digest.finalize());
            let commit_value = before_publish(&stream_sha256, total_bytes)?;
            self.revalidate()?;
            self.publish_temporary(&temporary, overwrite)?;
            Ok((stream_sha256, total_bytes, commit_value))
        })();
        if result.is_err() {
            let _ = self.parent.remove_file(&temporary);
        }
        result
    }

    fn publish_temporary(&self, temporary: &OsString, overwrite: bool) -> CoreResult<()> {
        self.revalidate()?;
        if overwrite {
            // Atomic same-directory replacement. Never remove the old
            // destination first. External concurrent writers remain a
            // documented platform limitation until CAS support is qualified.
            self.parent.rename(temporary, &self.parent, &self.leaf)?;
        } else {
            // Atomic no-clobber publication, even if another process creates
            // the destination between revalidation and commit.
            self.parent.hard_link(temporary, &self.parent, &self.leaf)?;
            self.parent.remove_file(temporary)?;
        }
        self.parent.try_clone()?.into_std_file().sync_all()?;
        Ok(())
    }

    pub fn create_folder(&self) -> CoreResult<()> {
        self.revalidate()?;
        if self.before.is_some() {
            return Err(CoreError::ExecutionFailed("Folder already exists".into()));
        }
        self.parent.create_dir(&self.leaf)?;
        Ok(())
    }
}

fn rename_exclusive(
    source_parent: &Dir,
    source: &OsStr,
    destination_parent: &Dir,
    destination: &OsStr,
    expected_source: &Identity,
) -> CoreResult<()> {
    let _ = expected_source;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        rustix::fs::renameat_with(
            source_parent,
            source,
            destination_parent,
            destination,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(|error| std::io::Error::from(error).into())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (
            source_parent,
            source,
            destination_parent,
            destination,
            expected_source,
        );
        Err(CoreError::ExecutorUnavailable(
            "Atomic no-clobber file moves are unavailable on this platform".into(),
        ))
    }
}

struct PreparedFile {
    path: PinnedPath,
    paired: Option<PinnedPath>,
    digest: String,
}
#[derive(Default)]
pub struct FileBroker {
    prepared: Mutex<HashMap<Uuid, PreparedFile>>,
}

impl FileBroker {
    pub(crate) fn preparation_guard(&self, id: Uuid) -> PreparationGuard<'_> {
        PreparationGuard { files: self, id }
    }

    pub async fn prepare(&self, proposal: &mut ActionProposal) -> CoreResult<()> {
        if let Action::CompareFiles { first, second } = &proposal.action {
            let first_path = first.clone();
            let second_path = second.clone();
            let (
                first,
                second,
                first_before,
                second_before,
                first_sha,
                second_sha,
                first_parent,
                second_parent,
            ) = super::io::bounded_read(move |_| {
                let first = PinnedPath::open(&first_path)?;
                let second = PinnedPath::open(&second_path)?;
                let first_before = first.snapshot_identity()?.ok_or_else(|| {
                    CoreError::InvalidAction(
                        "First comparison target must be an existing regular file".into(),
                    )
                })?;
                let second_before = second.snapshot_identity()?.ok_or_else(|| {
                    CoreError::InvalidAction(
                        "Second comparison target must be an existing regular file".into(),
                    )
                })?;
                if first_before.directory || second_before.directory {
                    return Err(CoreError::PolicyDenied(
                        "File comparison is enabled for regular files only".into(),
                    ));
                }
                let first_sha = first.digest(MAX_BYTES)?;
                let second_sha = second.digest(MAX_BYTES)?;
                let first_parent = first.parent_identity()?;
                let second_parent = second.parent_identity()?;
                Ok((
                    first,
                    second,
                    first_before,
                    second_before,
                    first_sha,
                    second_sha,
                    first_parent,
                    second_parent,
                ))
            })
            .await?;
            proposal.metadata.insert(
                "file_source_precondition".into(),
                serde_json::to_string(&Some(first_before))?,
            );
            proposal.metadata.insert(
                "file_precondition".into(),
                serde_json::to_string(&Some(second_before))?,
            );
            proposal.metadata.insert("file_sha256".into(), first_sha);
            proposal
                .metadata
                .insert("file_second_sha256".into(), second_sha);
            proposal
                .metadata
                .insert("file_source_parent_identity".into(), first_parent);
            proposal
                .metadata
                .insert("file_parent_identity".into(), second_parent);
            crate::verification::bind_required_outcome(proposal)?;
            let prepared = PreparedFile {
                path: first,
                paired: Some(second),
                digest: crate::policy::approval_digest(proposal)?,
            };
            self.prepared
                .lock()
                .map_err(|_| CoreError::ExecutionFailed("File broker unavailable".into()))?
                .insert(proposal.id, prepared);
            return Ok(());
        }
        if let Action::CopyFile {
            source,
            destination,
        } = &proposal.action
        {
            let source_path = source.clone();
            let destination_path = destination.clone();
            let (
                source,
                destination,
                source_before,
                destination_before,
                sha256,
                source_parent,
                destination_parent,
            ) = super::io::bounded_read(move |_| {
                if source_path == destination_path {
                    return Err(CoreError::InvalidAction(
                        "Copy source and destination must be different paths".into(),
                    ));
                }
                let source = PinnedPath::open(&source_path)?;
                let destination = PinnedPath::open(&destination_path)?;
                let source_before = source.snapshot_identity()?.ok_or_else(|| {
                    CoreError::InvalidAction("Copy source must be an existing regular file".into())
                })?;
                if source_before.directory {
                    return Err(CoreError::PolicyDenied(
                        "Copy is enabled for regular files only".into(),
                    ));
                }
                let destination_before = destination.snapshot_identity()?;
                if destination_before.is_some() {
                    return Err(CoreError::ApprovalRejected(
                        "Copy destination already exists; Sage will not overwrite it".into(),
                    ));
                }
                let sha256 = source.digest(MAX_BYTES)?;
                let source_parent = source.parent_identity()?;
                let destination_parent = destination.parent_identity()?;
                Ok((
                    source,
                    destination,
                    source_before,
                    destination_before,
                    sha256,
                    source_parent,
                    destination_parent,
                ))
            })
            .await?;
            proposal.metadata.insert(
                "file_source_precondition".into(),
                serde_json::to_string(&Some(source_before))?,
            );
            proposal.metadata.insert(
                "file_precondition".into(),
                serde_json::to_string(&destination_before)?,
            );
            proposal.metadata.insert("file_sha256".into(), sha256);
            proposal
                .metadata
                .insert("file_source_parent_identity".into(), source_parent);
            proposal
                .metadata
                .insert("file_parent_identity".into(), destination_parent);
            crate::verification::bind_required_outcome(proposal)?;
            let prepared = PreparedFile {
                path: source,
                paired: Some(destination),
                digest: crate::policy::approval_digest(proposal)?,
            };
            self.prepared
                .lock()
                .map_err(|_| CoreError::ExecutionFailed("File broker unavailable".into()))?
                .insert(proposal.id, prepared);
            return Ok(());
        }
        if let Action::MoveFile {
            source,
            destination,
        } = &proposal.action
        {
            let source_path = source.clone();
            let destination_path = destination.clone();
            let (
                source,
                destination,
                source_before,
                destination_before,
                sha256,
                source_parent,
                destination_parent,
            ) = super::io::bounded_read(move |_| {
                if source_path == destination_path {
                    return Err(CoreError::InvalidAction(
                        "Move source and destination must be different paths".into(),
                    ));
                }
                let source = PinnedPath::open(&source_path)?;
                let destination = PinnedPath::open(&destination_path)?;
                let source_before = source.snapshot_identity()?.ok_or_else(|| {
                    CoreError::InvalidAction("Move source must be an existing regular file".into())
                })?;
                if source_before.directory {
                    return Err(CoreError::PolicyDenied(
                        "Move is enabled for regular files only".into(),
                    ));
                }
                let destination_before = destination.snapshot_identity()?;
                if destination_before.is_some() {
                    return Err(CoreError::ApprovalRejected(
                        "Move destination already exists; Sage will not overwrite it".into(),
                    ));
                }
                let sha256 = source.digest(MAX_BYTES)?;
                let source_parent = source.parent_identity()?;
                let destination_parent = destination.parent_identity()?;
                Ok((
                    source,
                    destination,
                    source_before,
                    destination_before,
                    sha256,
                    source_parent,
                    destination_parent,
                ))
            })
            .await?;
            proposal.metadata.insert(
                "file_source_precondition".into(),
                serde_json::to_string(&Some(source_before))?,
            );
            proposal.metadata.insert(
                "file_precondition".into(),
                serde_json::to_string(&destination_before)?,
            );
            proposal.metadata.insert("file_sha256".into(), sha256);
            proposal
                .metadata
                .insert("file_source_parent_identity".into(), source_parent);
            proposal
                .metadata
                .insert("file_parent_identity".into(), destination_parent);
            crate::verification::bind_required_outcome(proposal)?;
            let prepared = PreparedFile {
                path: source,
                paired: Some(destination),
                digest: crate::policy::approval_digest(proposal)?,
            };
            self.prepared
                .lock()
                .map_err(|_| CoreError::ExecutionFailed("File broker unavailable".into()))?
                .insert(proposal.id, prepared);
            return Ok(());
        }
        let path = match &proposal.action {
            Action::ReadFile { path, .. }
            | Action::ReadImageText { path }
            | Action::ListDirectory { path, .. }
            | Action::SearchFiles { root: path, .. }
            | Action::WriteFile { path, .. }
            | Action::DeleteFile { path }
            | Action::CreateFolder { path } => path,
            _ => return Ok(()),
        };
        let path = path.clone();
        let directory = matches!(
            proposal.action,
            Action::ListDirectory { .. } | Action::SearchFiles { .. }
        );
        let pinned = super::io::bounded_read(move |_| {
            if directory {
                PinnedPath::open_directory(&path)
            } else {
                PinnedPath::open(&path)
            }
        })
        .await?;
        proposal.metadata.insert(
            "file_precondition".into(),
            serde_json::to_string(&pinned.before)?,
        );
        if matches!(proposal.action, Action::CreateFolder { .. }) && crate::folder_organization::is_member(proposal) {
            proposal.metadata.insert("file_parent_identity".into(), pinned.parent_identity()?);
        }
        if matches!(proposal.action, Action::DeleteFile { .. }) {
            let before = pinned.snapshot_identity()?.ok_or_else(|| {
                CoreError::InvalidAction("Delete target must be an existing regular file".into())
            })?;
            if before.directory {
                return Err(CoreError::PolicyDenied(
                    "Delete is enabled for regular files only".into(),
                ));
            }
            let sha256 = pinned.digest(MAX_BYTES)?;
            proposal.metadata.insert("file_sha256".into(), sha256);
            proposal
                .metadata
                .insert("file_parent_identity".into(), pinned.parent_identity()?);
        }
        if matches!(proposal.action, Action::SearchFiles { .. } | Action::ReadImageText { .. })
            || crate::document_set::member(proposal)?.is_some()
        {
            crate::verification::bind_required_outcome(proposal)?;
        }
        let prepared = PreparedFile {
            path: pinned,
            paired: None,
            digest: crate::policy::approval_digest(proposal)?,
        };
        self.prepared
            .lock()
            .map_err(|_| CoreError::ExecutionFailed("File broker unavailable".into()))?
            .insert(proposal.id, prepared);
        Ok(())
    }
    pub fn discard(&self, id: Uuid) {
        if let Ok(mut files) = self.prepared.lock() {
            files.remove(&id);
        }
    }
    pub fn take(
        &self,
        proposal: &ActionProposal,
        grant: &CapabilityGrant,
    ) -> CoreResult<PinnedPath> {
        let prepared = self.take_prepared(proposal, grant)?;
        if prepared.paired.is_some() {
            return Err(CoreError::CapabilityRejected(
                "A paired file action requires both prepared handles".into(),
            ));
        }
        prepared.path.revalidate()?;
        Ok(prepared.path)
    }

    pub fn take_pair(
        &self,
        proposal: &ActionProposal,
        grant: &CapabilityGrant,
    ) -> CoreResult<(PinnedPath, PinnedPath)> {
        let mut prepared = self.take_prepared(proposal, grant)?;
        let destination = prepared.paired.take().ok_or_else(|| {
            CoreError::CapabilityRejected("No paired file handles were prepared".into())
        })?;
        prepared.path.revalidate()?;
        destination.revalidate()?;
        Ok((prepared.path, destination))
    }

    fn take_prepared(
        &self,
        proposal: &ActionProposal,
        grant: &CapabilityGrant,
    ) -> CoreResult<PreparedFile> {
        let prepared = self
            .prepared
            .lock()
            .map_err(|_| CoreError::ExecutionFailed("File broker unavailable".into()))?
            .remove(&proposal.id)
            .ok_or_else(|| CoreError::CapabilityRejected("No prepared file handle".into()))?;
        if prepared.digest != grant.action_digest
            || prepared.digest != crate::policy::approval_digest(proposal)?
        {
            return Err(CoreError::CapabilityRejected(
                "Prepared file does not match grant".into(),
            ));
        }
        Ok(prepared)
    }
}

pub(crate) struct PreparationGuard<'a> {
    files: &'a FileBroker,
    id: Uuid,
}
impl Drop for PreparationGuard<'_> {
    fn drop(&mut self) {
        self.files.discard(self.id);
    }
}

pub fn hash_file(path: &Path) -> CoreResult<String> {
    hash_file_with_size(path).map(|(digest, _)| digest)
}

pub fn hash_file_with_size(path: &Path) -> CoreResult<(String, u64)> {
    PinnedPath::open(path)?.digest_with_size(MAX_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_received_copy_verifies_large_files_without_replacing_existing_content() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("source");
        let bytes = vec![0x5a; MAX_BYTES as usize + 1];
        std::fs::write(&source, &bytes).unwrap();
        let hash = format!("{:x}", Sha256::digest(&bytes));
        let destination = root.join("copy");
        let control = sage_companion::TransferControl::default();
        PinnedPath::open(&destination).unwrap().native_transfer_copy_from(std::fs::File::open(&source).unwrap(), bytes.len() as u64, &hash, &control).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), bytes);
        assert!(PinnedPath::open(&destination).unwrap().native_transfer_copy_from(std::fs::File::open(&source).unwrap(), bytes.len() as u64, &hash, &control).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), bytes);
        let stopped = root.join("stopped");
        control.request_stop();
        assert!(matches!(PinnedPath::open(&stopped).unwrap().native_transfer_copy_from(std::fs::File::open(&source).unwrap(), bytes.len() as u64, &hash, &control), Err(CoreError::Cancelled)));
        assert!(!stopped.exists());
    }

    #[test]
    fn native_received_copy_rejects_changed_bytes_and_a_destination_created_after_review() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("source");
        std::fs::write(&source, b"received bytes").unwrap();
        let destination = root.join("copy");
        let pinned = PinnedPath::open(&destination).unwrap();
        let control = sage_companion::TransferControl::default();
        assert!(matches!(pinned.native_transfer_copy_from(std::fs::File::open(&source).unwrap(), 14, &"00".repeat(32), &control), Err(CoreError::VerificationFailed(_))));
        assert!(!destination.exists());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1, "failed copy removed private staging");
        std::fs::write(&destination, b"user file").unwrap();
        assert!(pinned.native_transfer_copy_from(std::fs::File::open(&source).unwrap(), 14, &"00".repeat(32), &control).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"user file");
    }

    #[test]
    fn exclusive_write_and_changed_target_are_enforced() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap().join("note");
        let prepared = PinnedPath::open(&path).unwrap();
        std::fs::write(&path, "external").unwrap();
        assert!(prepared.write(b"agent", false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");
        let prepared = PinnedPath::open(&path).unwrap();
        prepared.write(b"replacement", true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement");
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn move_is_atomic_no_clobber_and_preserves_file_identity() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("source.txt");
        let destination = root.join("destination.txt");
        std::fs::write(&source, b"approved bytes").unwrap();
        let pinned_source = PinnedPath::open(&source).unwrap();
        let pinned_destination = PinnedPath::open(&destination).unwrap();
        let identity = pinned_source.snapshot_identity().unwrap().unwrap();
        pinned_source
            .rename_no_replace_to(&pinned_destination)
            .unwrap();
        assert!(!source.exists());
        assert_eq!(std::fs::read(&destination).unwrap(), b"approved bytes");
        assert_eq!(
            PinnedPath::open(&destination)
                .unwrap()
                .snapshot_identity()
                .unwrap(),
            Some(identity)
        );

        let conflicted_source = root.join("conflicted-source.txt");
        let conflicted_destination = root.join("existing-destination.txt");
        std::fs::write(&conflicted_source, b"keep source").unwrap();
        std::fs::write(&conflicted_destination, b"keep destination").unwrap();
        let pinned_source = PinnedPath::open(&conflicted_source).unwrap();
        let pinned_destination = PinnedPath::open(&conflicted_destination).unwrap();
        assert!(
            pinned_source
                .rename_no_replace_to(&pinned_destination)
                .is_err()
        );
        assert_eq!(std::fs::read(&conflicted_source).unwrap(), b"keep source");
        assert_eq!(
            std::fs::read(&conflicted_destination).unwrap(),
            b"keep destination"
        );
    }
    #[cfg(unix)]
    #[test]
    fn symlink_replacement_cannot_redirect_a_prepared_write() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("parent")).unwrap();
        std::fs::create_dir(root.join("outside")).unwrap();
        let prepared = PinnedPath::open(&root.join("parent/file")).unwrap();
        std::fs::rename(root.join("parent"), root.join("original")).unwrap();
        symlink(root.join("outside"), root.join("parent")).unwrap();
        prepared.write(b"approved", false).unwrap();
        assert!(!root.join("outside/file").exists());
        assert_eq!(
            std::fs::read(root.join("original/file")).unwrap(),
            b"approved"
        );
        assert!(PinnedPath::open(&root.join("parent/file")).is_err());
    }
    #[test]
    fn read_limit_is_applied_to_the_open_handle() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap().join("large");
        std::fs::write(&path, [1; 100]).unwrap();
        assert!(PinnedPath::open(&path).unwrap().read(10).is_err());
    }
}
