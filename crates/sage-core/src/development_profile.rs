//! Development-only profile validation, before accessing any OS credential.
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::{CoreError, CoreResult};

const MARKER: &str = ".sage-development-profile";
const MARKER_BYTES: &[u8] = b"Sage development profile v1\n";

pub fn validate(directory: &Path) -> CoreResult<PathBuf> {
    let invalid = || CoreError::Storage("A private Sage development profile is required".into());
    if !directory.is_absolute() {
        return Err(invalid());
    }
    // Pin the final directory and marker without following symbolic links.
    let root = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW).bits() as i32)
        .open(directory)?;
    let metadata = root.metadata()?;
    let owner = rustix::process::geteuid().as_raw();
    if !metadata.is_dir() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
        return Err(invalid());
    }
    let marker = rustix::fs::openat(
        &root,
        MARKER,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let marker = std::fs::File::from(marker);
    let marker_metadata = marker.metadata()?;
    if !marker_metadata.is_file()
        || marker_metadata.uid() != owner
        || marker_metadata.mode() & 0o077 != 0
        || marker_metadata.nlink() != 1
        || marker_metadata.len() != MARKER_BYTES.len() as u64
    {
        return Err(invalid());
    }
    let mut bytes = Vec::with_capacity(MARKER_BYTES.len() + 1);
    marker
        .take((MARKER_BYTES.len() + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes != MARKER_BYTES {
        return Err(invalid());
    }
    let canonical = directory.canonicalize()?;
    let current = canonical.symlink_metadata()?;
    if current.dev() != metadata.dev() || current.ino() != metadata.ino() {
        return Err(invalid());
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn marker(directory: &Path) {
        std::fs::write(directory.join(MARKER), MARKER_BYTES).unwrap();
        std::fs::set_permissions(
            directory.join(MARKER),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }

    #[test]
    fn requires_an_owned_private_profile_and_marker() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(validate(Path::new("relative")).is_err());
        assert!(validate(root.path()).is_err());
        marker(root.path());
        assert_eq!(
            validate(root.path()).unwrap(),
            root.path().canonicalize().unwrap()
        );
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(validate(root.path()).is_err());
        assert_eq!(root.path().metadata().unwrap().mode() & 0o777, 0o755);
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(
            root.path().join(MARKER),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(validate(root.path()).is_err());
        marker(root.path());
        std::fs::write(root.path().join(MARKER), b"unrelated profile").unwrap();
        assert!(validate(root.path()).is_err());
    }

    #[test]
    fn rejects_directory_marker_and_hardlink_aliases() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("profile");
        std::fs::create_dir(&profile).unwrap();
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700)).unwrap();
        marker(&profile);
        let alias = root.path().join("alias");
        symlink(&profile, &alias).unwrap();
        assert!(validate(&alias).is_err());
        let marker_path = profile.join(MARKER);
        let saved = root.path().join("saved-marker");
        std::fs::rename(&marker_path, &saved).unwrap();
        symlink(&saved, &marker_path).unwrap();
        assert!(validate(&profile).is_err());
        std::fs::remove_file(&marker_path).unwrap();
        std::fs::hard_link(&saved, &marker_path).unwrap();
        assert!(validate(&profile).is_err());
    }
}
