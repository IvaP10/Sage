//! Ordinary, owner-only local credential files. No OS credential service.
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::Mutex,
};

use rustix::fs::{AtFlags, FlockOperation, Mode, OFlags};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{
    CoreError, CoreResult,
    secrets::{SecretBytes, SecretStore},
};

const MAX_VALUE_BYTES: usize = 16 * 1024;
const VAULT_DIRECTORY: &str = "credentials";

pub struct FileSecretStore {
    root: File,
    directory: File,
    lock: File,
    lane: Mutex<()>,
}

impl FileSecretStore {
    pub fn open(root: &Path) -> CoreResult<Self> {
        if !root.is_absolute() {
            return Err(invalid());
        }
        if !root.exists() {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root)?;
        }
        let root = File::from(
            rustix::fs::open(
                root,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| access_error("open profile", error))?,
        );
        validate_directory(&root).map_err(|error| access_error("validate profile", error))?;
        match rustix::fs::mkdirat(&root, VAULT_DIRECTORY, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(access_error("create directory", error)),
        }
        let directory = File::from(
            rustix::fs::openat(
                &root,
                VAULT_DIRECTORY,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| access_error("open directory", error))?,
        );
        validate_directory(&directory)
            .map_err(|error| access_error("validate directory", error))?;
        let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let lock_fd = match rustix::fs::openat(
            &directory,
            ".lock",
            flags | OFlags::CREATE | OFlags::EXCL,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::EXIST) => {
                rustix::fs::openat(&directory, ".lock", flags, Mode::empty())
                    .map_err(|error| access_error("open existing lock", error))?
            }
            Err(error) => return Err(access_error("create lock", error)),
        };
        let lock = File::from(lock_fd);
        validate_file(&lock, Some(0)).map_err(|error| access_error("validate lock", error))?;
        Ok(Self {
            root,
            directory,
            lock,
            lane: Mutex::new(()),
        })
    }

    fn location(&self, account: &str) -> CoreResult<(&File, String)> {
        if account.is_empty() || account.len() > 512 || account.chars().any(char::is_control) {
            return Err(invalid());
        }
        if account == "local-ipc-v2" {
            // Same raw owner-only transport key that the Mac launcher uses.
            return Ok((&self.root, "ipc-auth-v2.key".into()));
        }
        Ok((
            &self.directory,
            format!("{:x}.key", Sha256::digest(account.as_bytes())),
        ))
    }

    fn with_lock<T>(&self, operation: impl FnOnce() -> CoreResult<T>) -> CoreResult<T> {
        let _lane = self.lane.lock().map_err(|_| invalid())?;
        rustix::fs::flock(&self.lock, FlockOperation::LockExclusive).map_err(|_| invalid())?;
        struct Unlock<'a>(&'a File);
        impl Drop for Unlock<'_> {
            fn drop(&mut self) {
                let _ = rustix::fs::flock(self.0, FlockOperation::Unlock);
            }
        }
        let _disk = Unlock(&self.lock);
        validate_directory(&self.root)?;
        validate_directory(&self.directory)?;
        operation()
    }

    fn read_locked(&self, account: &str) -> CoreResult<Option<SecretBytes>> {
        let (directory, name) = self.location(account)?;
        let fd = match rustix::fs::openat(
            directory,
            name.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(_) => return Err(invalid()),
        };
        let mut file = File::from(fd);
        let metadata = validate_file(&file, None)?;
        let mut bytes = Zeroizing::new(Vec::with_capacity(metadata.len() as usize));
        (&mut file)
            .take(MAX_VALUE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        let after = validate_file(&file, None)?;
        if bytes.len() > MAX_VALUE_BYTES
            || bytes.len() as u64 != metadata.len()
            || metadata.dev() != after.dev()
            || metadata.ino() != after.ino()
            || metadata.len() != after.len()
            || metadata.mtime() != after.mtime()
            || metadata.mtime_nsec() != after.mtime_nsec()
            || metadata.ctime() != after.ctime()
            || metadata.ctime_nsec() != after.ctime_nsec()
        {
            return Err(invalid());
        }
        Ok(Some(SecretBytes::new(std::mem::take(&mut *bytes))))
    }

    fn write_locked(&self, account: &str, secret: &SecretBytes, replace: bool) -> CoreResult<bool> {
        if secret.expose().is_empty()
            || secret.expose().len() > MAX_VALUE_BYTES
            || (account == "local-ipc-v2" && secret.expose().len() != 32)
        {
            return Err(invalid());
        }
        let (directory, name) = self.location(account)?;
        // Refuse an existing hostile entry; never follow it or edit its inode.
        if self.read_locked(account)?.is_some() && !replace {
            return Ok(false);
        }
        let staged = format!(".pending-{}", uuid::Uuid::new_v4());
        let result = (|| {
            let fd = rustix::fs::openat(
                directory,
                staged.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )
            .map_err(|_| invalid())?;
            let mut file = File::from(fd);
            file.write_all(secret.expose())?;
            file.sync_all()?;
            validate_file(&file, Some(secret.expose().len() as u64))?;
            if replace {
                rustix::fs::renameat(directory, staged.as_str(), directory, name.as_str())
                    .map_err(|_| invalid())?;
            } else {
                match rustix::fs::renameat_with(
                    directory,
                    staged.as_str(),
                    directory,
                    name.as_str(),
                    rustix::fs::RenameFlags::NOREPLACE,
                ) {
                    Ok(()) => {}
                    Err(rustix::io::Errno::EXIST) => return Ok(false),
                    Err(_) => return Err(invalid()),
                }
            }
            directory.sync_all()?;
            Ok(true)
        })();
        let _ = rustix::fs::unlinkat(directory, staged.as_str(), AtFlags::empty());
        result
    }
}

impl SecretStore for FileSecretStore {
    fn get(&self, account: &str) -> CoreResult<Option<SecretBytes>> {
        self.with_lock(|| self.read_locked(account))
    }
    fn set(&self, account: &str, secret: &SecretBytes) -> CoreResult<()> {
        self.with_lock(|| self.write_locked(account, secret, true).map(|_| ()))
    }
    fn delete(&self, account: &str) -> CoreResult<()> {
        self.with_lock(|| {
            if self.read_locked(account)?.is_none() {
                return Ok(());
            }
            let (directory, name) = self.location(account)?;
            rustix::fs::unlinkat(directory, name.as_str(), AtFlags::empty())
                .map_err(|_| invalid())?;
            directory.sync_all()?;
            Ok(())
        })
    }
    fn get_or_create(&self, account: &str, length: usize) -> CoreResult<SecretBytes> {
        if !(1..=MAX_VALUE_BYTES).contains(&length) {
            return Err(invalid());
        }
        self.with_lock(|| {
            if let Some(value) = self.read_locked(account)? {
                if value.expose().len() != length {
                    return Err(invalid());
                }
                return Ok(value);
            }
            let value = crate::secrets::random_secret(length)?;
            if self.write_locked(account, &value, false)? {
                return Ok(value);
            }
            let published = self.read_locked(account)?.ok_or_else(invalid)?;
            if published.expose().len() != length {
                return Err(invalid());
            }
            Ok(published)
        })
    }
}

fn validate_directory(file: &File) -> CoreResult<()> {
    let metadata = file.metadata()?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_file(file: &File, length: Option<u64>) -> CoreResult<std::fs::Metadata> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o177 != 0
        || metadata.mode() & 0o400 == 0
        || metadata.nlink() != 1
        || metadata.len() > MAX_VALUE_BYTES as u64
        || length.is_some_and(|length| metadata.len() != length)
    {
        return Err(invalid());
    }
    Ok(metadata)
}

fn access_error(operation: &str, error: impl std::fmt::Display) -> CoreError {
    CoreError::SecretStore(format!("Could not {operation} for local storage: {error}"))
}

fn invalid() -> CoreError {
    CoreError::SecretStore("Local credential files must be owned by your account, private, regular and within size limits.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::{Arc, Barrier};

    fn private_directory() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    #[test]
    fn local_credentials_create_a_missing_private_profile() {
        let parent = private_directory();
        let root = parent.path().join("new-profile");
        let store = FileSecretStore::open(&root).unwrap();
        assert_eq!(root.metadata().unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            store
                .get_or_create("database-v2", 32)
                .unwrap()
                .expose()
                .len(),
            32
        );
    }

    fn entry(root: &Path, account: &str) -> std::path::PathBuf {
        root.join(VAULT_DIRECTORY)
            .join(format!("{:x}.key", Sha256::digest(account.as_bytes())))
    }

    #[test]
    fn local_credentials_round_trip_restart_and_remove_with_private_modes() {
        let root = private_directory();
        let account = "model-connection-v1/fixture/account";
        let store = FileSecretStore::open(root.path()).unwrap();
        assert!(store.get(account).unwrap().is_none());
        store
            .set(account, &SecretBytes::new(b"fixture-private-key".to_vec()))
            .unwrap();
        assert_eq!(
            store.get(account).unwrap().unwrap().expose(),
            b"fixture-private-key"
        );
        let path = entry(root.path(), account);
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            path.parent().unwrap().metadata().unwrap().mode() & 0o777,
            0o700
        );
        assert!(
            !path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("fixture")
        );
        drop(store);
        let reopened = FileSecretStore::open(root.path()).unwrap();
        assert_eq!(
            reopened.get(account).unwrap().unwrap().expose(),
            b"fixture-private-key"
        );
        reopened
            .set(account, &SecretBytes::new(b"replacement".to_vec()))
            .unwrap();
        assert_eq!(
            reopened.get(account).unwrap().unwrap().expose(),
            b"replacement"
        );
        reopened.delete(account).unwrap();
        reopened.delete(account).unwrap();
        assert!(reopened.get(account).unwrap().is_none());
        assert!(
            std::fs::read_dir(root.path().join(VAULT_DIRECTORY))
                .unwrap()
                .all(|item| !item
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".pending-"))
        );
    }

    #[test]
    fn independent_store_instances_publish_one_database_and_transport_key() {
        for _ in 0..24 {
            let root = private_directory();
            for account in ["database-v2", "local-ipc-v2"] {
                let barrier = Arc::new(Barrier::new(12));
                let jobs: Vec<_> = (0..12)
                    .map(|_| {
                        let path = root.path().to_path_buf();
                        let barrier = barrier.clone();
                        std::thread::spawn(move || {
                            barrier.wait();
                            let store = FileSecretStore::open(&path)?;
                            store.get_or_create(account, 32)
                        })
                    })
                    .collect();
                let settled: Vec<_> = jobs.into_iter().map(|job| job.join().unwrap()).collect();
                let values: Vec<_> = settled.into_iter().map(Result::unwrap).collect();
                assert!(
                    values
                        .iter()
                        .all(|value| value.expose() == values[0].expose())
                );
                assert_eq!(values[0].expose().len(), 32);
                if account == "local-ipc-v2" {
                    assert_eq!(
                        std::fs::read(root.path().join("ipc-auth-v2.key")).unwrap(),
                        values[0].expose()
                    );
                }
            }
        }
    }

    #[test]
    fn local_credentials_reject_hostile_entries_without_following_or_mutating_them() {
        for case in 0..5 {
            let root = private_directory();
            let store = FileSecretStore::open(root.path()).unwrap();
            let target = root.path().join("unrelated");
            std::fs::write(&target, b"keep-this-fixture").unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
            let destination = entry(root.path(), "database-v2");
            match case {
                0 => symlink(&target, &destination).unwrap(),
                1 => std::fs::hard_link(&target, &destination).unwrap(),
                2 => std::fs::create_dir(&destination).unwrap(),
                3 => std::fs::write(&destination, vec![0; MAX_VALUE_BYTES + 1]).unwrap(),
                4 => {
                    std::fs::write(&destination, b"public-fixture").unwrap();
                    std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o644))
                        .unwrap();
                }
                _ => unreachable!(),
            }
            assert!(store.get("database-v2").is_err(), "case {case}");
            assert!(
                store
                    .set("database-v2", &SecretBytes::new(vec![7; 32]))
                    .is_err()
            );
            assert!(store.delete("database-v2").is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"keep-this-fixture");
        }
    }

    #[test]
    fn local_credentials_refuse_shared_or_linked_directories_and_locks() {
        let parent = private_directory();
        let root = parent.path().join("profile");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(FileSecretStore::open(&root).is_err());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let alias = parent.path().join("alias");
        symlink(&root, &alias).unwrap();
        assert!(FileSecretStore::open(&alias).is_err());
        let other = private_directory();
        symlink(other.path(), root.join(VAULT_DIRECTORY)).unwrap();
        assert!(FileSecretStore::open(&root).is_err());
        std::fs::remove_file(root.join(VAULT_DIRECTORY)).unwrap();
        std::fs::create_dir(root.join(VAULT_DIRECTORY)).unwrap();
        std::fs::set_permissions(
            root.join(VAULT_DIRECTORY),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let target = other.path().join("untouched");
        std::fs::write(&target, []).unwrap();
        symlink(&target, root.join(VAULT_DIRECTORY).join(".lock")).unwrap();
        assert!(FileSecretStore::open(&root).is_err());
        assert_eq!(std::fs::metadata(&target).unwrap().len(), 0);
    }

    #[test]
    fn local_credentials_are_profile_separated_bounded_and_preserve_invalid_keys() {
        let first = private_directory();
        let second = private_directory();
        let store = FileSecretStore::open(first.path()).unwrap();
        let other = FileSecretStore::open(second.path()).unwrap();
        store
            .set("database-v2", &SecretBytes::new(vec![1; 31]))
            .unwrap();
        assert!(store.get_or_create("database-v2", 32).is_err());
        assert_eq!(
            store.get("database-v2").unwrap().unwrap().expose(),
            &[1; 31]
        );
        assert!(other.get("database-v2").unwrap().is_none());
        for account in ["", "invalid\naccount", &"x".repeat(513)] {
            assert!(store.get(account).is_err());
        }
        for length in [0, MAX_VALUE_BYTES + 1] {
            assert!(store.get_or_create("new", length).is_err());
            assert!(
                store
                    .set("new", &SecretBytes::new(vec![0; length]))
                    .is_err()
            );
        }
        assert!(
            store
                .set("local-ipc-v2", &SecretBytes::new(vec![0; 31]))
                .is_err()
        );
        assert!(store.get("new").unwrap().is_none());
    }

    #[test]
    fn local_database_reopens_without_os_credentials_and_preserves_legacy_files() {
        let root = private_directory();
        let legacy = root.path().join("sage.db");
        std::fs::write(&legacy, b"legacy-ciphertext-fixture").unwrap();
        let credentials = FileSecretStore::open(root.path()).unwrap();
        let database = root.path().join("local-state.db");
        let store = crate::storage::LocalStore::deferred(&database).unwrap();
        store.unlock(&credentials).unwrap();
        store
            .save_setting("local-storage-fixture", &"retained")
            .unwrap();
        store.checkpoint_audit(&credentials).unwrap();
        drop(store);
        drop(credentials);
        let credentials = FileSecretStore::open(root.path()).unwrap();
        let reopened = crate::storage::LocalStore::deferred(&database).unwrap();
        reopened.unlock(&credentials).unwrap();
        assert_eq!(
            reopened
                .load_setting::<String>("local-storage-fixture")
                .unwrap()
                .as_deref(),
            Some("retained")
        );
        assert_eq!(
            std::fs::read(&legacy).unwrap(),
            b"legacy-ciphertext-fixture"
        );
    }
}
