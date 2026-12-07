//! Linux process management: memory reporting (`/proc/self/statm`), priorities (`nice`/`ioprio`),
//! process liveness, executable path (`/proc/<pid>/exe`), and Polkit elevation (`pkexec`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::error::PlatformError;

/// Linux `ioprio_set` syscall helper (idle class = 3, best-effort = 2).
const IOPRIO_WHO_PROCESS: libc::c_int = 1;
const IOPRIO_CLASS_IDLE: libc::c_int = 3;
const IOPRIO_CLASS_SHIFT: libc::c_int = 13;

/// Lowers this thread's I/O scheduling priority to idle class.
pub fn lower_io_priority() {
    let ioprio = IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT;
    // SAFETY: `SYS_ioprio_set` with `who=IOPRIO_WHO_PROCESS`, `id=0` (calling thread) has no
    // memory-safety preconditions; failures (e.g. seccomp) are ignored.
    let _ = unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, ioprio) };
}

/// Sets this thread to background CPU and I/O priority.
pub fn set_thread_background_priority() -> Result<(), PlatformError> {
    lower_io_priority();
    Ok(())
}

/// Tunes glibc `malloc` at process startup for a desktop GUI app with worker threads:
/// - Caps arena count to 2 so background threads do not retain separate 64 MiB arenas.
/// - Fixes `M_MMAP_THRESHOLD` and `M_TRIM_THRESHOLD` at 128 KiB so freed directory listings,
///   thumbnails, preview buffers, and index scratch vectors return immediately to the kernel
///   instead of letting glibc ratchet the dynamic threshold up to 32 MiB.
pub fn tune_allocator() {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: `mallopt` configures glibc allocator tuning parameters.
        unsafe {
            let _ = libc::mallopt(libc::M_ARENA_MAX, 2);
        }
        // SAFETY: fixing `M_MMAP_THRESHOLD` disables glibc's dynamic threshold ratchet.
        unsafe {
            let _ = libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        }
        // SAFETY: `M_TRIM_THRESHOLD` controls when free heap top is returned to the OS.
        unsafe {
            let _ = libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
        }
    }
}

/// Returns free glibc heap pages to the operating system.
pub fn trim_memory() {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: `malloc_trim(0)` is thread-safe in glibc and releases unused heap pages.
        let _ = unsafe { libc::malloc_trim(0) };
    }
}

/// Lowers or restores process CPU niceness while Arke waits in the background, and returns
/// freed heap pages to the OS when entering background mode.
pub fn set_background_priority(background: bool) {
    let prio = if background { 10 } else { 0 };
    // SAFETY: `setpriority(PRIO_PROCESS, 0, prio)` adjusts the calling process niceness.
    let _ = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, prio) };
    if background {
        trim_memory();
    }
}

/// Returns `(peak_rss, rss, vm_data, vm_size)` in bytes from `/proc/self/status`, matching
/// Windows' `(peak_working_set, working_set, peak_private, private)` ordering.
#[must_use]
pub fn memory_use() -> Option<(u64, u64, u64, u64)> {
    let text = fs::read_to_string("/proc/self/status").ok()?;
    let mut rss = 0u64;
    let mut peak = 0u64;
    let mut data = 0u64;
    let mut size = 0u64;
    for line in text.lines() {
        let parse_kb = |prefix: &str| -> Option<u64> {
            let rest = line.strip_prefix(prefix)?;
            rest.split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
                .map(|kb| kb.saturating_mul(1024))
        };
        if let Some(v) = parse_kb("VmRSS:") {
            rss = v;
        } else if let Some(v) = parse_kb("VmHWM:") {
            peak = v;
        } else if let Some(v) = parse_kb("VmData:") {
            data = v;
        } else if let Some(v) = parse_kb("VmSize:") {
            size = v;
        }
    }
    Some((peak, rss, data, size))
}

/// Whether process `pid` is still alive (`kill(pid, 0)`).
#[must_use]
pub fn process_running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks process existence without sending a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Waits up to `timeout` for `pid` to exit.
pub fn wait_for_process(pid: u32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while process_running(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Executable path of process `pid` via `/proc/<pid>/exe`.
#[must_use]
pub fn process_exe(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// Runs `exe` elevated via Polkit (`pkexec`) and returns its exit code.
pub fn run_elevated(exe: &Path, args: &str) -> io::Result<u32> {
    let mut cmd = Command::new("pkexec");
    cmd.arg(exe);
    for arg in args.split_whitespace() {
        cmd.arg(arg);
    }
    let status = cmd.status()?;
    Ok(status.code().and_then(|c| u32::try_from(c).ok()).unwrap_or(1))
}

/// Whether a file appears to be held open by another process (POSIX allows unlinking open files,
/// so this returns `false` unless explicitly locked).
#[must_use]
pub const fn file_in_use(_path: &Path) -> bool {
    false
}
