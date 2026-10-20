//! Opt-in development probe. Ordinary packaged workers do not accept this API.
use std::{
    io,
    net::{SocketAddr, TcpStream},
    time::Duration,
};

pub fn run() -> io::Result<()> {
    let arguments: Vec<_> = std::env::args_os().skip(2).collect();
    if arguments.len() != 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "probe needs read, write and loopback targets",
        ));
    }
    let address: SocketAddr = arguments[2]
        .to_str()
        .and_then(|value| value.parse().ok())
        .filter(|address: &SocketAddr| address.ip().is_loopback())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "probe requires loopback"))?;
    let read = access(std::fs::read(&arguments[0]));
    let write = access(std::fs::write(&arguments[1], b"sage sandbox probe"));
    let network = access(TcpStream::connect_timeout(
        &address,
        Duration::from_millis(100),
    ));
    let subprocess = match std::process::Command::new("/usr/bin/true").status() {
        Ok(_) => "allowed",
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EAGAIN | libc::EPERM | libc::EACCES)
            ) =>
        {
            "denied"
        }
        Err(_) => "failed",
    };
    let heap_budget = if Vec::<u8>::new()
        .try_reserve_exact(super::heap_budget::MAX_HEAP_BYTES + 1)
        .is_err()
    {
        "denied"
    } else {
        "allowed"
    };
    // Only reserve address space; never touch the large mapping.
    // SAFETY: An anonymous PROT_NONE mapping has no backing file or readable data.
    let pointer = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            600 * 1024 * 1024,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    let virtual_growth = if pointer == libc::MAP_FAILED {
        if io::Error::last_os_error().raw_os_error() == Some(libc::ENOMEM) {
            "denied"
        } else {
            "failed"
        }
    } else {
        // SAFETY: This is the exact successful mapping above.
        unsafe {
            libc::munmap(pointer, 600 * 1024 * 1024);
        }
        "allowed"
    };
    println!(
        "{}",
        serde_json::json!({
            "read":read, "write":write, "network":network, "subprocess":subprocess,
            "heap_budget":heap_budget, "virtual_growth":virtual_growth
        })
    );
    Ok(())
}

fn access<T>(result: io::Result<T>) -> &'static str {
    match result {
        Ok(_) => "allowed",
        Err(error) if matches!(error.raw_os_error(), Some(libc::EPERM | libc::EACCES)) => "denied",
        Err(_) => "failed",
    }
}
