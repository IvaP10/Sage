//! macOS filesystem residency checks for explicitly offline tasks.
#![cfg(target_os = "macos")]
#![deny(unsafe_op_in_unsafe_fn)]

use std::{
    ffi::OsStr,
    fs, io,
    os::{
        fd::{AsFd, AsRawFd},
        macos::fs::MetadataExt,
        unix::ffi::OsStrExt,
    },
    path::{Component, Path, PathBuf},
};

const MAX_MOUNTS: usize = 4096;
// Darwin <sys/stat.h>. A dataless item needs a file provider to supply its contents.
const SF_DATALESS: u32 = 0x4000_0000;

#[derive(Debug)]
pub struct LocalVolumes {
    excluded: Vec<PathBuf>,
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "This task requires a downloaded file on a local volume outside cloud-managed folders.",
    )
}

fn path_field(field: &[libc::c_char]) -> PathBuf {
    let bytes = field
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect::<Vec<_>>();
    PathBuf::from(OsStr::from_bytes(&bytes))
}

fn is_local(record: &libc::statfs) -> bool {
    record.f_flags & libc::MNT_LOCAL as u32 != 0
        && path_field(&record.f_fstypename) != Path::new("autofs")
}

/// Check the volume of the exact open descriptor before accessing its contents.
pub fn check_handle(handle: &impl AsFd) -> io::Result<()> {
    let mut volume = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: The borrowed descriptor stays live and fstatfs fills the OS-sized output on success.
    if unsafe { libc::fstatfs(handle.as_fd().as_raw_fd(), volume.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Successful fstatfs initialized the whole statfs record.
    if is_local(&unsafe { volume.assume_init() }) {
        Ok(())
    } else {
        Err(denied())
    }
}

fn same_component(a: &OsStr, b: &OsStr) -> bool {
    a.as_bytes().eq_ignore_ascii_case(b.as_bytes())
}

fn managed_folder(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|name| same_component(name, OsStr::new("Library")))
        && path.file_name().is_some_and(|name| {
            ["CloudStorage", "Mobile Documents"]
                .iter()
                .any(|folder| same_component(name, OsStr::new(folder)))
        })
}

impl LocalVolumes {
    /// Read the cached kernel mount table without contacting fileservers or entering mountpoints.
    pub fn capture() -> io::Result<Self> {
        // SAFETY: A null pointer with a zero buffer requests only the number of mounts.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        let count = usize::try_from(count).map_err(|_| io::Error::last_os_error())?;
        let capacity = count
            .checked_add(16)
            .filter(|&n| n <= MAX_MOUNTS)
            .ok_or_else(|| {
                io::Error::other("The local mount table exceeds its inspection limit.")
            })?;
        let mut records = Vec::<libc::statfs>::with_capacity(capacity);
        let bytes =
            i32::try_from(capacity * size_of::<libc::statfs>()).map_err(io::Error::other)?;
        // SAFETY: The array has room for exactly the advertised byte count. Only initialized
        // records reported by getfsstat are subsequently exposed through set_len.
        let observed = unsafe { libc::getfsstat(records.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        let observed = usize::try_from(observed).map_err(|_| io::Error::last_os_error())?;
        if observed == 0 || observed >= capacity {
            return Err(io::Error::other(
                "The mount table changed during inspection.",
            ));
        }
        // SAFETY: getfsstat filled this many whole records, strictly within the allocated array.
        unsafe {
            records.set_len(observed);
        }
        let mut excluded = Vec::new();
        let mut local_root = false;
        for record in &records {
            let mount = path_field(&record.f_mntonname);
            if !mount.is_absolute() {
                return Err(denied());
            }
            if !is_local(record) {
                excluded.push(mount);
            } else if mount == Path::new("/") {
                local_root = true;
            }
        }
        if !local_root {
            return Err(denied());
        }
        Ok(Self { excluded })
    }

    pub fn check(&self, path: &Path) -> io::Result<()> {
        self.visit(path, 0)
    }

    fn visit(&self, path: &Path, links: usize) -> io::Result<()> {
        if !path.is_absolute() || links > 32 {
            return Err(denied());
        }
        let mut current = PathBuf::from("/");
        let mut components = path.components();
        while let Some(component) = components.next() {
            match component {
                Component::Normal(name) => current.push(name),
                Component::ParentDir => {
                    current.pop();
                    continue;
                }
                Component::RootDir | Component::CurDir => continue,
                Component::Prefix(_) => return Err(denied()),
            }
            if self.excluded.iter().any(|mount| {
                mount.components().count() == current.components().count()
                    && mount
                        .iter()
                        .zip(current.iter())
                        .all(|(a, b)| same_component(a, b))
            }) || managed_folder(&current)
            {
                return Err(denied());
            }
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.st_flags() & SF_DATALESS != 0 => return Err(denied()),
                Ok(metadata) if metadata.is_symlink() => {
                    let target = fs::read_link(&current)?;
                    current.pop();
                    return self.visit(&current.join(target).join(components.as_path()), links + 1);
                }
                Ok(_) => {}
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        && components.as_path().as_os_str().is_empty() =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

// Darwin <sys/resource.h>. These policies apply only to the calling thread.
const MATERIALIZE_DATALESS_FILES: libc::c_int = 3;
const THREAD_SCOPE: libc::c_int = 1;
const MATERIALIZATION_OFF: libc::c_int = 1;

unsafe extern "C" {
    fn getiopolicy_np(kind: libc::c_int, scope: libc::c_int) -> libc::c_int;
    fn setiopolicy_np(kind: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
}

fn set_policy(policy: libc::c_int) -> io::Result<()> {
    // SAFETY: The system call takes only enumerated integer values and touches this thread.
    if unsafe { setiopolicy_np(MATERIALIZE_DATALESS_FILES, THREAD_SCOPE, policy) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

struct RestorePolicy(libc::c_int);
impl Drop for RestorePolicy {
    fn drop(&mut self) {
        let _ = set_policy(self.0);
    }
}

/// Keep placeholder hydration disabled until the blocking filesystem call completes,
/// including after its async owner cancels. The caller's previous policy is then restored.
pub fn without_hydration<T>(operation: impl FnOnce() -> T) -> io::Result<T> {
    // SAFETY: Query the integer policy of this calling thread.
    let previous = unsafe { getiopolicy_np(MATERIALIZE_DATALESS_FILES, THREAD_SCOPE) };
    if previous < 0 {
        return Err(io::Error::last_os_error());
    }
    if previous == MATERIALIZATION_OFF {
        return Ok(operation());
    }
    set_policy(MATERIALIZATION_OFF)?;
    let restore = RestorePolicy(previous);
    let result = operation();
    set_policy(previous)?;
    std::mem::forget(restore);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_mounts_and_nested_thread_policy_are_scoped() {
        let mounts = LocalVolumes::capture().unwrap();
        mounts.check(Path::new("/private/tmp")).unwrap();
        let excluded = LocalVolumes {
            excluded: vec!["/private/tmp".into()],
        };
        assert!(
            excluded
                .check(Path::new("/tmp/no-network-fixture"))
                .is_err()
        );
        assert!(
            mounts
                .check(Path::new("/Library/CloudStorage/resident-fixture"))
                .is_err()
        );
        let get = || unsafe { getiopolicy_np(MATERIALIZE_DATALESS_FILES, THREAD_SCOPE) };
        let before = get();
        without_hydration(|| {
            assert_eq!(get(), MATERIALIZATION_OFF);
            without_hydration(|| assert_eq!(get(), MATERIALIZATION_OFF)).unwrap();
        })
        .unwrap();
        assert_eq!(get(), before);
    }
}
