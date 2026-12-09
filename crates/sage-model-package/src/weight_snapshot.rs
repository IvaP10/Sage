//! Read-only mapping of a private, unlinked model snapshot. Clean pages can
//! be reclaimed without discarding the verified bytes or pinning the model
//! in the application's heap.
use std::{fs::File, io, os::fd::AsRawFd, ptr::NonNull, slice};

pub(crate) struct WeightSnapshot {
    address: NonNull<u8>,
    length: usize,
}

// SAFETY: The mapping has no writable aliases. The exclusive backing file is
// consumed by the constructor and was unlinked before it received any data.
unsafe impl Send for WeightSnapshot {}
// SAFETY: Shared references only expose immutable bytes owned by the mapping.
unsafe impl Sync for WeightSnapshot {}

impl WeightSnapshot {
    pub(crate) fn new(file: File, length: usize) -> io::Result<Self> {
        if length == 0 || length > isize::MAX as usize || file.metadata()?.len() != length as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid model snapshot length",
            ));
        }
        // SAFETY: The file has exactly this length. No reference to its
        // descriptor remains after the constructor consumes it.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(address) = NonNull::new(address.cast()) else {
            // SAFETY: mmap succeeded, so this is the exact mapping to release.
            unsafe { libc::munmap(address, length) };
            return Err(io::Error::other("Model snapshot has a null mapping"));
        };
        Ok(Self { address, length })
    }
}

impl AsRef<[u8]> for WeightSnapshot {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: The read-only mapping remains alive for the borrow.
        unsafe { slice::from_raw_parts(self.address.as_ptr(), self.length) }
    }
}

impl Drop for WeightSnapshot {
    fn drop(&mut self) {
        // SAFETY: This object owns exactly the returned address and length.
        unsafe { libc::munmap(self.address.as_ptr().cast(), self.length) };
    }
}
