//! Native iPhone host for Sage's signed local pairing and reviewed transfers.
//! The C ABI carries bounded commands and events. Native code owns unlocked
//! private storage and the user interface. No background listener or RPC.

#![deny(unsafe_op_in_unsafe_fn)]

mod client;
mod pairing;
mod storage;
mod wire;

use std::{
    ffi::c_int,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    os::fd::BorrowedFd,
    path::{Path, PathBuf},
    slice, str,
    sync::{Arc, Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

use sage_companion::SessionHandle;
use tokio::{
    runtime::{Builder, Runtime},
    sync::{mpsc, watch},
};
use zeroize::Zeroizing;

use crate::{
    client::{Client, Command},
    storage::Storage,
    wire::{Event, Request},
};

const MAX_PATH: usize = 4096;
const MAX_COMMAND: usize = 24 * 1024;
const MAX_EVENT: usize = 24 * 1024;
const NOFOLLOW_NONBLOCK: c_int = libc::O_NOFOLLOW | libc::O_NONBLOCK;

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("Private companion storage is unavailable")]
    Storage,
    #[error("Could not read or write private companion storage")]
    Io(#[from] std::io::Error),
    #[error("Review the current device or item before continuing")]
    InvalidReview,
    #[error("The requested companion connection is unavailable")]
    Disconnected,
    #[error("Finish the current companion operation first")]
    Busy,
    #[error("Companion operation stopped")]
    Stopped,
    #[error("The exported bytes did not match the verified item")]
    Content,
    #[error("The phone's clock is unavailable")]
    Clock,
    #[error("Choose one regular file")]
    Selection,
    #[error(transparent)]
    Peer(#[from] sage_peer::PeerError),
    #[error(transparent)]
    Pairing(#[from] sage_peer::PairingTransportError),
    #[error(transparent)]
    Transfer(#[from] sage_companion::CompanionError),
}

fn timestamp() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .map_err(|_| Error::Clock)
}

fn runtime() -> Result<&'static Runtime> {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("sage-companion")
        .enable_all()
        .build()?;
    let _ = RUNTIME.set(runtime);
    Ok(RUNTIME.get().expect("runtime initialized"))
}

/// Opaque native UI owner. Dropping its command sender settles the connection
/// on the shared runtime without waiting on the calling thread.
pub struct SageMobileClient {
    commands: mpsc::Sender<Command>,
    stop: watch::Sender<u64>,
    connected: Arc<Mutex<Option<SessionHandle>>>,
    events: Mutex<mpsc::Receiver<Event>>,
    root: PathBuf,
}

impl SageMobileClient {
    fn open(path: &Path) -> Result<Self> {
        let runtime = runtime()?;
        let identity = Storage::identity(path)?;
        let (storage, inbox) = Storage::open(path, identity.peer_id())?;
        let (commands, requests) = mpsc::channel(16);
        let (output, events) = mpsc::channel(64);
        let (stop, stops) = watch::channel(0);
        let connected = Arc::new(Mutex::new(None));
        runtime.spawn(
            Client::new(
                identity,
                storage,
                inbox,
                requests,
                output,
                stops,
                connected.clone(),
            )
            .run(),
        );
        Ok(Self {
            commands,
            stop,
            connected,
            events: Mutex::new(events),
            root: path.to_owned(),
        })
    }

    fn submit(&self, epoch: u64, request: Request, file: Option<File>) -> bool {
        self.commands
            .try_send(Command {
                epoch,
                request,
                file,
            })
            .is_ok()
    }

    fn request_stop(&self) {
        let connected = self.connected.lock();
        self.stop
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        if let Some(session) = connected.as_deref().ok().and_then(Option::as_ref) {
            session.disconnect();
        }
    }

    fn snapshot(&self, epoch: u64, mut source: File) -> Result<File> {
        let metadata = source.metadata()?;
        let size = metadata.len();
        if !metadata.is_file() || size > sage_companion::MAX_FILE_BYTES {
            return Err(Error::Selection);
        }
        let mut snapshot = tempfile::tempfile_in(&self.root)?;
        let mut buffer = Zeroizing::new(vec![0; sage_companion::MAX_CHUNK_BYTES]);
        let mut copied = 0_u64;
        loop {
            if epoch != *self.stop.borrow() || self.commands.is_closed() {
                return Err(Error::Stopped);
            }
            let count = source.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            copied += count as u64;
            if copied > size {
                return Err(Error::Selection);
            }
            snapshot.write_all(&buffer[..count])?;
        }
        if copied != size || source.metadata()?.modified()? != metadata.modified()? {
            return Err(Error::Selection);
        }
        snapshot.seek(SeekFrom::Start(0))?;
        Ok(snapshot)
    }
}

/// # Safety
/// The pointer must reference a readable slice of the stated length for
/// this call. The path must be an unlocked, app-owned private directory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sage_mobile_open(
    path: *const u8,
    path_len: usize,
) -> *mut SageMobileClient {
    if path.is_null() || path_len == 0 || path_len > MAX_PATH {
        return std::ptr::null_mut();
    }
    // SAFETY: the native caller promises a readable slice for this call.
    let path = unsafe { slice::from_raw_parts(path, path_len) };
    let Ok(path) = str::from_utf8(path) else {
        return std::ptr::null_mut();
    };
    match SageMobileClient::open(Path::new(path)) {
        Ok(client) => Box::into_raw(Box::new(client)),
        Err(_) => std::ptr::null_mut(),
    }
}

/// # Safety
/// The client must remain live and bytes must be readable for the stated
/// length. For prepare_file the caller keeps the freshly opened selected
/// descriptor and its native read coordination active for this call, which
/// stages a private bounded snapshot. Every other command passes -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sage_mobile_submit(
    client: *const SageMobileClient,
    bytes: *const u8,
    len: usize,
    fd: c_int,
) -> bool {
    if client.is_null() || bytes.is_null() || len == 0 || len > MAX_COMMAND {
        return false;
    }
    // SAFETY: caller owns the client and the input buffer for this call.
    let (client, bytes) = unsafe { (&*client, slice::from_raw_parts(bytes, len)) };
    let Ok(request) = serde_json::from_slice::<Request>(bytes) else {
        return false;
    };
    let epoch = *client.stop.borrow();
    let file = match (&request, fd) {
        (Request::PrepareFile { .. }, 0..) => {
            // SAFETY: the descriptor stays open until this call returns.
            let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
            let Ok(owned) = borrowed.try_clone_to_owned() else {
                return false;
            };
            let Ok(snapshot) = client.snapshot(epoch, File::from(owned)) else {
                return false;
            };
            Some(snapshot)
        }
        (Request::PrepareFile { .. }, _) => return false,
        (_, -1) => None,
        _ => return false,
    };
    client.submit(epoch, request, file)
}

/// Returns the byte length, 0 when empty, or -1 when unavailable. The output
/// buffer must be at least SAGE_MOBILE_EVENT_CAPACITY bytes.
///
/// # Safety
/// The client must remain live. The output must be writable for this call
/// and must not overlap the client.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sage_mobile_poll(
    client: *const SageMobileClient,
    output: *mut u8,
    capacity: usize,
) -> isize {
    if client.is_null() || output.is_null() || capacity < MAX_EVENT {
        return -1;
    }
    // SAFETY: caller owns the client for this call.
    let Ok(mut events) = (unsafe { &*client }).events.lock() else {
        return -1;
    };
    let event = match events.try_recv() {
        Ok(event) => event,
        Err(mpsc::error::TryRecvError::Empty) => return 0,
        Err(mpsc::error::TryRecvError::Disconnected) => return -1,
    };
    let Ok(bytes) = serde_json::to_vec(&event).map(Zeroizing::new) else {
        return -1;
    };
    if bytes.len() > MAX_EVENT {
        return -1;
    }
    // SAFETY: bytes is bounded by the caller's writable output capacity.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
    bytes.len() as isize
}

/// # Safety
/// The pointer must refer to a live client throughout the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sage_mobile_stop(client: *const SageMobileClient) {
    if !client.is_null() {
        // SAFETY: caller owns the client for this call.
        unsafe { &*client }.request_stop();
    }
}

/// # Safety
/// Only pass a pointer returned by sage_mobile_open. Free it exactly once
/// and do not access it concurrently with this operation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sage_mobile_close(client: *mut SageMobileClient) {
    if !client.is_null() {
        // SAFETY: ownership returned exactly once by the native caller.
        let client = unsafe { Box::from_raw(client) };
        client.request_stop();
    }
}
