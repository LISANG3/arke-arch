//! Linux single-instance Unix Domain Socket IPC (`$XDG_RUNTIME_DIR/arke/arke.sock`).

use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::instance::{Asked, Quit, Reply, Request, SendOutcome, decode, encode, same_file};

const MAX_MESSAGE_BYTES: usize = 512 * 1024;

fn socket_path() -> PathBuf {
    let dir = arke_platform::paths::runtime_dir();
    let profile = if cfg!(debug_assertions) { "-dbg" } else { "" };
    let portable = arke_platform::paths::portable_dir().map_or_else(String::new, |p| {
        let key = p.to_string_lossy();
        format!("-p{:016x}", arke_core::hash::fnv1a(key.as_bytes()))
    });
    dir.join(format!("arke{profile}{portable}.sock"))
}

/// Owns the bound Unix Domain Socket; holding it makes this process the resident Arke.
pub(crate) struct Listener {
    socket: UnixListener,
    path: PathBuf,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Whether a resident Arke is currently accepting connections on the socket.
pub(crate) fn resident_exists() -> bool {
    let path = socket_path();
    if !path.exists() {
        return false;
    }
    UnixStream::connect(&path).is_ok()
}

/// Tries to become the resident Arke by binding the Unix socket (cleaning up a stale socket file
/// if no live process answers).
pub(crate) fn listen() -> Option<Listener> {
    let path = socket_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    if path.exists() {
        if UnixStream::connect(&path).is_ok() {
            return None;
        }
        // Stale socket left after a crash.
        let _ = fs::remove_file(&path);
    }
    let socket = UnixListener::bind(&path).ok()?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Some(Listener { socket, path })
}

/// Serves requests on a background thread until the listener is closed or `Request::Quit` runs.
pub(crate) fn serve<R: Into<Reply>>(
    listener: Listener,
    handler: impl Fn(Request) -> R + Send + 'static,
) {
    arke_platform::spawn_thread("arke-ipc-server", move || {
        for incoming in listener.socket.incoming() {
            let Ok(mut stream) = incoming else {
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let Ok(bytes) = read_frame(&mut stream) else {
                continue;
            };
            let Some(req) = decode(&bytes) else {
                continue;
            };
            let reply: Reply = handler(req).into();
            let payload = match reply {
                Reply::Status(ok) => vec![u8::from(ok)],
                Reply::Data(data) => {
                    let mut out = Vec::with_capacity(1 + data.len());
                    out.push(2);
                    out.extend_from_slice(&data);
                    out
                }
            };
            let _ = write_frame(&mut stream, &payload);
        }
    });
}

/// Sends a non-API request to the resident Arke.
pub(crate) fn send(req: &Request, timeout: Duration) -> SendOutcome {
    let path = socket_path();
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return SendOutcome::NoServer;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    if write_frame(&mut stream, &encode(req)).is_err() {
        return SendOutcome::Failed;
    }
    match read_frame(&mut stream) {
        Ok(reply) if reply.first() == Some(&1) => SendOutcome::Delivered,
        _ => SendOutcome::Failed,
    }
}

/// Sends a `--api` JSON request to the resident Arke and returns its reply bytes.
pub(crate) fn ask(json: &str, timeout: Duration) -> Asked {
    let path = socket_path();
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return Asked::NoServer;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    if write_frame(&mut stream, &encode(&Request::Api(json.to_owned()))).is_err() {
        return Asked::Failed;
    }
    match read_frame(&mut stream) {
        Ok(reply) if reply.first() == Some(&2) => Asked::Replied(reply[1..].to_vec()),
        _ => Asked::Failed,
    }
}

/// Executable path of process `pid`.
pub(crate) fn process_exe(pid: u32) -> Option<PathBuf> {
    arke_platform::linux::process::process_exe(pid)
}

/// Asks the resident Arke running `exe` to quit, checking peer credentials via `SO_PEERCRED`.
pub(crate) fn quit_resident_of(exe: &Path, timeout: Duration) -> Quit {
    let path = socket_path();
    let Ok(stream) = UnixStream::connect(&path) else {
        return Quit::Gone;
    };
    if let Some(pid) = peer_pid(&stream)
        && let Some(other_exe) = process_exe(pid)
        && !same_file(exe, &other_exe)
    {
        return Quit::OtherCopy(other_exe);
    }
    drop(stream);

    if send(&Request::Quit, timeout) == SendOutcome::NoServer {
        return Quit::Gone;
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !resident_exists() {
            return Quit::Gone;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if resident_exists() {
        Quit::StillRunning
    } else {
        Quit::Gone
    }
}

fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` is a valid writable `libc::ucred` struct of size `len`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if rc == 0 && cred.pid > 0 {
        u32::try_from(cred.pid).ok()
    } else {
        None
    }
}

fn write_frame(stream: &mut UnixStream, payload: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(payload)?;
    stream.flush()
}

fn read_frame(stream: &mut UnixStream) -> std::io::Result<Vec<u8>> {
    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr)?;
    let len = u32::from_le_bytes(hdr) as usize;
    if len > MAX_MESSAGE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "IPC frame exceeds limit",
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    Ok(buf)
}
