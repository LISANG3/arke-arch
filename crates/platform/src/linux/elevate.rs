//! Polkit (`pkexec`) elevated file operation execution on Linux.
//!
//! When an operation fails with `PermissionDenied` (e.g. modifying `/etc` or `/usr`) and the user
//! confirms "Continue as administrator", Arke spawns `pkexec <current_exe> --elevated-op`, sends the
//! serialized [`SettledOp`] on stdin, and streams progress and the final outcome back on stdout as
//! JSON lines. Because `run_helper` executes before GPUI/Wayland initializes, the root helper has
//! no display dependency even when `pkexec` strips session environment variables.

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use arke_core::failure::FailReason;
use serde::{Deserialize, Serialize};

use crate::error::PlatformError;
use crate::linux::{drives, fileops};
use crate::types::{FileOp, ItemFailure, Landing, OpOutcome, OpProgress, Placed, Seen, SettledOp};

/// CLI flag invoking the elevated file-operation helper.
pub const HELPER_ARG: &str = "--elevated-op";

/// Whether this process is already running with effective UID 0 (`root`).
#[must_use]
pub fn is_root() -> bool {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Whether `pkexec` is available on the host.
fn has_pkexec() -> bool {
    static HAS_PKEXEC: OnceLock<bool> = OnceLock::new();
    *HAS_PKEXEC.get_or_init(|| {
        Path::new("/usr/bin/pkexec").is_file()
            || std::env::var_os("PATH").is_some_and(|paths| {
                std::env::split_paths(&paths).any(|dir| dir.join("pkexec").is_file())
            })
    })
}

/// Whether asking Polkit for administrator elevation can help for `paths`.
#[must_use]
pub fn can_elevate(paths: &[PathBuf]) -> bool {
    !is_root()
        && has_pkexec()
        && !paths
            .iter()
            .any(|p| arke_core::remote::is_remote(p) || drives::is_network_path(p))
}

#[derive(Serialize, Deserialize)]
enum WireFileOp {
    Copy { sources: Vec<PathBuf>, dest: PathBuf },
    Move { sources: Vec<PathBuf>, dest: PathBuf },
    Delete { paths: Vec<PathBuf>, recycle: bool },
    Rename { path: PathBuf, new_name: String },
    RenameMany { items: Vec<(PathBuf, String)> },
    NewFolder { parent: PathBuf, name: String },
    NewFile { parent: PathBuf, name: String },
}

#[derive(Serialize, Deserialize)]
enum WireLanding {
    Free,
    Renamed(String),
    Replaces,
    Duplicate,
}

#[derive(Serialize, Deserialize)]
struct WirePlaced {
    source: PathBuf,
    folder: PathBuf,
    landing: WireLanding,
}

#[derive(Serialize, Deserialize)]
struct WireSeen {
    path: PathBuf,
    size: u64,
    modified_secs: Option<(u64, u32)>,
}

#[derive(Serialize, Deserialize)]
struct WireSettledOp {
    op: WireFileOp,
    items: Vec<WirePlaced>,
    replaced: Vec<WireSeen>,
    emptied: Vec<PathBuf>,
    drop_properties: bool,
}

#[derive(Serialize, Deserialize)]
struct WireFailure {
    path: PathBuf,
    reason: u8,
    detail: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireMessage {
    Approved,
    Progress {
        done: u64,
        work_done: u64,
        work_total: u64,
        work_in_bytes: bool,
        bytes: u64,
        bytes_total: u64,
    },
    Done,
    Cancelled,
    Items {
        failed: Vec<WireFailure>,
    },
    Stopped {
        partial: Option<String>,
        failed: Vec<WireFailure>,
    },
    Error {
        text: String,
    },
}

fn reason_to_u8(r: FailReason) -> u8 {
    match r {
        FailReason::InUse => 0,
        FailReason::AccessDenied => 1,
        FailReason::ReadOnly => 2,
        FailReason::PathTooLong => 3,
        FailReason::NoRecycleBin => 4,
        FailReason::TooBigForBin => 5,
        FailReason::BadName => 6,
        FailReason::BadNameInside => 7,
        FailReason::DiskFull => 8,
        FailReason::Offline => 9,
        FailReason::Gone => 10,
        FailReason::DriveGone => 11,
        FailReason::NameTaken => 12,
        FailReason::PropertiesLost => 13,
        FailReason::Other => 14,
    }
}

const fn reason_from_u8(v: u8) -> FailReason {
    match v {
        0 => FailReason::InUse,
        1 => FailReason::AccessDenied,
        2 => FailReason::ReadOnly,
        3 => FailReason::PathTooLong,
        4 => FailReason::NoRecycleBin,
        5 => FailReason::TooBigForBin,
        6 => FailReason::BadName,
        7 => FailReason::BadNameInside,
        8 => FailReason::DiskFull,
        9 => FailReason::Offline,
        10 => FailReason::Gone,
        11 => FailReason::DriveGone,
        12 => FailReason::NameTaken,
        13 => FailReason::PropertiesLost,
        _ => FailReason::Other,
    }
}

fn encode_settled(s: &SettledOp) -> WireSettledOp {
    let op = match &s.op {
        FileOp::Copy { sources, dest } => WireFileOp::Copy {
            sources: sources.clone(),
            dest: dest.clone(),
        },
        FileOp::Move { sources, dest } => WireFileOp::Move {
            sources: sources.clone(),
            dest: dest.clone(),
        },
        FileOp::Delete { paths, recycle } => WireFileOp::Delete {
            paths: paths.clone(),
            recycle: *recycle,
        },
        FileOp::Rename { path, new_name } => WireFileOp::Rename {
            path: path.clone(),
            new_name: new_name.clone(),
        },
        FileOp::RenameMany { items } => WireFileOp::RenameMany {
            items: items.clone(),
        },
        FileOp::NewFolder { parent, name } => WireFileOp::NewFolder {
            parent: parent.clone(),
            name: name.clone(),
        },
        FileOp::NewFile { parent, name } => WireFileOp::NewFile {
            parent: parent.clone(),
            name: name.clone(),
        },
    };
    let items = s
        .items
        .iter()
        .map(|p| WirePlaced {
            source: p.source.clone(),
            folder: p.folder.clone(),
            landing: match &p.landing {
                Landing::Free => WireLanding::Free,
                Landing::Renamed(n) => WireLanding::Renamed(n.clone()),
                Landing::Replaces => WireLanding::Replaces,
                Landing::Duplicate => WireLanding::Duplicate,
            },
        })
        .collect();
    let replaced = s
        .replaced
        .iter()
        .map(|seen| WireSeen {
            path: seen.path.clone(),
            size: seen.size,
            modified_secs: seen
                .modified
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| (d.as_secs(), d.subsec_nanos())),
        })
        .collect();
    WireSettledOp {
        op,
        items,
        replaced,
        emptied: s.emptied.clone(),
        drop_properties: s.drop_properties,
    }
}

fn decode_settled(w: WireSettledOp) -> SettledOp {
    let op = match w.op {
        WireFileOp::Copy { sources, dest } => FileOp::Copy { sources, dest },
        WireFileOp::Move { sources, dest } => FileOp::Move { sources, dest },
        WireFileOp::Delete { paths, recycle } => FileOp::Delete { paths, recycle },
        WireFileOp::Rename { path, new_name } => FileOp::Rename { path, new_name },
        WireFileOp::RenameMany { items } => FileOp::RenameMany { items },
        WireFileOp::NewFolder { parent, name } => FileOp::NewFolder { parent, name },
        WireFileOp::NewFile { parent, name } => FileOp::NewFile { parent, name },
    };
    let items = w
        .items
        .into_iter()
        .map(|p| Placed {
            source: p.source,
            folder: p.folder,
            landing: match p.landing {
                WireLanding::Free => Landing::Free,
                WireLanding::Renamed(n) => Landing::Renamed(n),
                WireLanding::Replaces => Landing::Replaces,
                WireLanding::Duplicate => Landing::Duplicate,
            },
        })
        .collect();
    let replaced = w
        .replaced
        .into_iter()
        .map(|seen| Seen {
            path: seen.path,
            size: seen.size,
            modified: seen
                .modified_secs
                .map(|(s, ns)| UNIX_EPOCH + Duration::new(s, ns)),
        })
        .collect();
    SettledOp {
        op,
        items,
        replaced,
        emptied: w.emptied,
        drop_properties: w.drop_properties,
    }
}

fn encode_failures(failed: Vec<ItemFailure>) -> Vec<WireFailure> {
    failed
        .into_iter()
        .map(|f| WireFailure {
            path: f.path,
            reason: reason_to_u8(f.reason),
            detail: f.detail,
        })
        .collect()
}

fn decode_failures(failed: Vec<WireFailure>) -> Vec<ItemFailure> {
    failed
        .into_iter()
        .map(|f| ItemFailure::new(f.path, reason_from_u8(f.reason), f.detail))
        .collect()
}

/// Runs `settled` in an elevated `pkexec` helper process, streaming progress back to `progress`.
pub fn perform_elevated(
    settled: &SettledOp,
    progress: &Arc<OpProgress>,
) -> Result<OpOutcome, PlatformError> {
    let exe = std::env::current_exe().map_err(PlatformError::Io)?;
    let encoded = serde_json::to_string(&encode_settled(settled)).map_err(PlatformError::Encode)?;

    let mut child = Command::new("pkexec")
        .arg(&exe)
        .arg(HELPER_ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(PlatformError::Io)?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{encoded}");
        let _ = stdin.flush();
    }

    let stdout = child.stdout.take().ok_or(PlatformError::HostGone)?;
    let child_pid = child.id();
    let finished_flag = Arc::new(AtomicBool::new(false));
    let cancel_progress = Arc::clone(progress);
    let cancel_done = Arc::clone(&finished_flag);
    // Forward user cancellation to the child process group while it is running.
    let _cancel_watcher = std::thread::Builder::new()
        .name("arke-elevate-cancel".into())
        .spawn(move || {
            while !cancel_done.load(Ordering::Acquire) {
                if cancel_progress.cancel.load(Ordering::Relaxed) {
                    if let Ok(pid) = i32::try_from(child_pid) {
                        // SAFETY: sending `SIGTERM` to the child process we spawned.
                        let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });

    let mut approved = false;
    let mut final_result: Option<Result<OpOutcome, PlatformError>> = None;

    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let Ok(msg) = serde_json::from_str::<WireMessage>(line.trim()) else {
            continue;
        };
        match msg {
            WireMessage::Approved => {
                approved = true;
                progress.approved.store(true, Ordering::Relaxed);
            }
            WireMessage::Progress {
                done,
                work_done,
                work_total,
                work_in_bytes,
                bytes,
                bytes_total,
            } => {
                progress.done.store(done, Ordering::Relaxed);
                progress.work_done.store(work_done, Ordering::Relaxed);
                progress.work_total.store(work_total, Ordering::Relaxed);
                progress
                    .work_in_bytes
                    .store(work_in_bytes, Ordering::Relaxed);
                progress.bytes.store(bytes, Ordering::Relaxed);
                progress.bytes_total.store(bytes_total, Ordering::Relaxed);
            }
            WireMessage::Done => {
                final_result = Some(Ok(OpOutcome::Done));
            }
            WireMessage::Cancelled => {
                final_result = Some(Ok(OpOutcome::Cancelled));
            }
            WireMessage::Items { failed } => {
                final_result = Some(Err(PlatformError::Items {
                    failed: decode_failures(failed),
                }));
            }
            WireMessage::Stopped { partial, failed } => {
                final_result = Some(Err(PlatformError::Stopped {
                    partial,
                    failed: decode_failures(failed),
                }));
            }
            WireMessage::Error { text } => {
                final_result = Some(Err(PlatformError::Host(text)));
            }
        }
    }

    let status = child.wait().map_err(PlatformError::Io)?;
    finished_flag.store(true, Ordering::Release);

    if let Some(res) = final_result {
        return res;
    }

    // `pkexec` exits with 126 when the user dismisses the Polkit authentication dialog,
    // or 127 when authorization fails before running the helper.
    if !approved && matches!(status.code(), Some(126 | 127)) {
        progress.refused.store(true, Ordering::Relaxed);
        return Ok(OpOutcome::Cancelled);
    }

    if progress.cancel.load(Ordering::Relaxed) {
        return Ok(OpOutcome::Cancelled);
    }

    let stderr_text = child
        .stderr
        .take()
        .and_then(|mut s| {
            let mut buf = String::new();
            io::Read::read_to_string(&mut s, &mut buf).ok()?;
            Some(buf.trim().to_owned())
        })
        .unwrap_or_default();
    if stderr_text.is_empty() {
        Err(PlatformError::HostGone)
    } else {
        Err(PlatformError::Host(stderr_text))
    }
}

fn write_msg(out: &mut impl Write, msg: &WireMessage) {
    if let Ok(line) = serde_json::to_string(msg) {
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

/// Entry point for `arke --elevated-op` running under `pkexec`.
#[must_use]
pub fn run_helper() -> ExitCode {
    let stdin = io::stdin();
    let stdout = Arc::new(parking_lot::Mutex::new(io::stdout()));

    // Notify parent immediately that Polkit approved and the helper is running.
    write_msg(&mut *stdout.lock(), &WireMessage::Approved);

    let mut line = String::new();
    if stdin.read_line(&mut line).is_err() || line.trim().is_empty() {
        write_msg(
            &mut *stdout.lock(),
            &WireMessage::Error {
                text: "missing elevated operation payload".to_owned(),
            },
        );
        return ExitCode::FAILURE;
    }

    let settled = match serde_json::from_str::<WireSettledOp>(line.trim()) {
        Ok(wire) => decode_settled(wire),
        Err(err) => {
            write_msg(
                &mut *stdout.lock(),
                &WireMessage::Error {
                    text: format!("invalid elevated operation payload: {err}"),
                },
            );
            return ExitCode::FAILURE;
        }
    };

    let progress = Arc::new(OpProgress::default());
    let stop_reporter = Arc::new(AtomicBool::new(false));
    let rep_progress = Arc::clone(&progress);
    let rep_stop = Arc::clone(&stop_reporter);
    let rep_out = Arc::clone(&stdout);
    let reporter = std::thread::Builder::new()
        .name("arke-elevate-progress".into())
        .spawn(move || {
            while !rep_stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(80));
                if rep_stop.load(Ordering::Acquire) {
                    break;
                }
                let msg = WireMessage::Progress {
                    done: rep_progress.done.load(Ordering::Relaxed),
                    work_done: rep_progress.work_done.load(Ordering::Relaxed),
                    work_total: rep_progress.work_total.load(Ordering::Relaxed),
                    work_in_bytes: rep_progress.work_in_bytes.load(Ordering::Relaxed),
                    bytes: rep_progress.bytes.load(Ordering::Relaxed),
                    bytes_total: rep_progress.bytes_total.load(Ordering::Relaxed),
                };
                write_msg(&mut *rep_out.lock(), &msg);
            }
        });

    let (result, _undo) = fileops::file_op_settled(&settled, &progress);
    stop_reporter.store(true, Ordering::Release);
    if let Ok(handle) = reporter {
        let _ = handle.join();
    }

    let final_msg = match result {
        Ok(OpOutcome::Done) => WireMessage::Done,
        Ok(OpOutcome::Cancelled) => WireMessage::Cancelled,
        Err(PlatformError::Items { failed }) => WireMessage::Items {
            failed: encode_failures(failed),
        },
        Err(PlatformError::Stopped { partial, failed }) => WireMessage::Stopped {
            partial,
            failed: encode_failures(failed),
        },
        Err(err) => WireMessage::Error {
            text: err.to_string(),
        },
    };
    write_msg(&mut *stdout.lock(), &final_msg);
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settled_op_wire_round_trip() {
        let settled = SettledOp {
            op: FileOp::Copy {
                sources: vec![PathBuf::from("/tmp/a.txt")],
                dest: PathBuf::from("/etc/demo"),
            },
            items: vec![Placed {
                source: PathBuf::from("/tmp/a.txt"),
                folder: PathBuf::from("/etc/demo"),
                landing: Landing::Renamed("a (1).txt".to_owned()),
            }],
            replaced: vec![Seen {
                path: PathBuf::from("/etc/demo/old.txt"),
                size: 42,
                modified: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            }],
            emptied: vec![PathBuf::from("/tmp/src")],
            drop_properties: true,
        };
        let json = serde_json::to_string(&encode_settled(&settled));
        assert!(json.is_ok());
        let decoded = serde_json::from_str::<WireSettledOp>(&json.unwrap_or_default())
            .map(decode_settled);
        assert!(decoded.is_ok());
        assert_eq!(decoded.ok(), Some(settled));
    }
}
