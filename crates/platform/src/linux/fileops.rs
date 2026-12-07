//! Linux file operations engine: copy (reflink `FICLONE` -> `copy_file_range` -> buffered),
//! move (atomic `rename` -> cross-device copy+delete), delete/trash, rename, new folder/file,
//! conflict checking, progress reporting, cancellation and undo.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use arke_core::failure::FailReason;

use crate::error::PlatformError;
use crate::linux::trash;
use crate::types::{
    FileOp, Found, ItemFailure, Landing, OpOutcome, OpProgress, Placed, PutBack, SettledOp, Undo,
};

/// Linux `FICLONE` ioctl request number (`_IOW(0x94, 9, int)` = `0x4004_9409`).
const FICLONE: libc::Ioctl = 0x4004_9409;
/// Copy chunk size (1 MiB) so progress updates smoothly and cancellation responds promptly.
const COPY_CHUNK: usize = 1024 * 1024;

/// Runs a plain [`FileOp`] without pre-settled conflicts.
pub fn file_op(op: &FileOp) -> Result<OpOutcome, PlatformError> {
    let progress = Arc::new(OpProgress::default());
    let settled = SettledOp::unchecked(op.clone());
    file_op_settled(&settled, &progress).0
}

/// Runs a [`SettledOp`] with progress, cancellation and undo tracking.
pub fn file_op_settled(
    settled: &SettledOp,
    progress: &Arc<OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    match &settled.op {
        FileOp::Copy { .. } => run_copy_or_move(settled, false, progress),
        FileOp::Move { .. } => run_copy_or_move(settled, true, progress),
        FileOp::Delete { paths, recycle } => run_delete(paths, *recycle, progress),
        FileOp::Rename { path, new_name } => run_rename_many(&[(path.clone(), new_name.clone())], progress),
        FileOp::RenameMany { items } => run_rename_many(items, progress),
        FileOp::NewFolder { parent, name } => run_new_folder(parent, name),
        FileOp::NewFile { parent, name } => run_new_file(parent, name),
    }
}

/// Undoes a completed operation (`PutBack` or `Remove` to trash).
pub fn undo_tracked(
    undo: &Undo,
    progress: &Arc<OpProgress>,
) -> Result<OpOutcome, PlatformError> {
    match undo {
        Undo::PutBack(items) => {
            progress
                .work_total
                .store(items.len() as u64, Ordering::Relaxed);
            let mut failed = Vec::new();
            for item in items {
                if progress.cancel.load(Ordering::Relaxed) {
                    return if failed.is_empty() {
                        Ok(OpOutcome::Cancelled)
                    } else {
                        Err(PlatformError::Stopped {
                            partial: None,
                            failed,
                        })
                    };
                }
                match trash::put_back(item) {
                    Ok(()) => {}
                    Err(PlatformError::Items { failed: mut f }) => failed.append(&mut f),
                    Err(PlatformError::Missing { name }) => {
                        return Err(PlatformError::Missing { name });
                    }
                    Err(PlatformError::Io(e)) => {
                        failed.push(ItemFailure::io(PathBuf::from(&item.now), &e));
                    }
                    Err(other) => return Err(other),
                }
                progress.done.fetch_add(1, Ordering::Relaxed);
                progress.work_done.fetch_add(1, Ordering::Relaxed);
            }
            if failed.is_empty() {
                Ok(OpOutcome::Done)
            } else {
                Err(PlatformError::Items { failed })
            }
        }
        Undo::Remove(paths) => run_delete(paths, true, progress).0,
    }
}

fn run_new_folder(parent: &Path, name: &str) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let target = parent.join(name);
    match fs::create_dir(&target) {
        Ok(()) => (Ok(OpOutcome::Done), Some(Undo::Remove(vec![target]))),
        Err(err) => (
            Err(PlatformError::Items {
                failed: vec![ItemFailure::io(target, &err)],
            }),
            None,
        ),
    }
}

fn run_new_file(parent: &Path, name: &str) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let target = parent.join(name);
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
    {
        Ok(_) => (Ok(OpOutcome::Done), Some(Undo::Remove(vec![target]))),
        Err(err) => (
            Err(PlatformError::Items {
                failed: vec![ItemFailure::io(target, &err)],
            }),
            None,
        ),
    }
}

fn run_rename_many(
    items: &[(PathBuf, String)],
    progress: &Arc<OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    progress
        .work_total
        .store(items.len() as u64, Ordering::Relaxed);
    let mut put_backs = Vec::new();
    let mut failed = Vec::new();
    for (src, new_name) in items {
        if progress.cancel.load(Ordering::Relaxed) {
            let undo = (!put_backs.is_empty()).then_some(Undo::PutBack(put_backs));
            let res = if failed.is_empty() {
                Ok(OpOutcome::Cancelled)
            } else {
                Err(PlatformError::Stopped {
                    partial: None,
                    failed,
                })
            };
            return (res, undo);
        }
        let Some(parent) = src.parent() else {
            failed.push(ItemFailure::new(
                src.clone(),
                FailReason::Other,
                "no parent directory".to_owned(),
            ));
            continue;
        };
        let dst = parent.join(new_name);
        if src != &dst && fs::symlink_metadata(&dst).is_ok() {
            failed.push(ItemFailure::new(
                dst,
                FailReason::NameTaken,
                "target already exists".to_owned(),
            ));
            continue;
        }
        let orig_name = src
            .file_name()
            .map_or_else(Default::default, |n| n.to_string_lossy().into_owned());
        match fs::rename(src, &dst) {
            Ok(()) => {
                put_backs.push(PutBack {
                    now: dst.to_string_lossy().into_owned(),
                    parent: parent.to_path_buf(),
                    name: orig_name,
                });
            }
            Err(err) => failed.push(ItemFailure::io(src.clone(), &err)),
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
        progress.work_done.fetch_add(1, Ordering::Relaxed);
    }
    let undo = (!put_backs.is_empty()).then_some(Undo::PutBack(put_backs));
    let res = if failed.is_empty() {
        Ok(OpOutcome::Done)
    } else {
        Err(PlatformError::Items { failed })
    };
    (res, undo)
}

fn run_delete(
    paths: &[PathBuf],
    recycle: bool,
    progress: &Arc<OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    progress
        .work_total
        .store(paths.len() as u64, Ordering::Relaxed);
    let mut put_backs = Vec::new();
    let mut failed = Vec::new();
    for path in paths {
        if progress.cancel.load(Ordering::Relaxed) {
            let undo = (recycle && !put_backs.is_empty()).then_some(Undo::PutBack(put_backs));
            let res = if failed.is_empty() {
                Ok(OpOutcome::Cancelled)
            } else {
                Err(PlatformError::Stopped {
                    partial: None,
                    failed,
                })
            };
            return (res, undo);
        }
        if recycle {
            match trash::trash_item(path) {
                Ok(pb) => put_backs.push(pb),
                Err(err) => failed.push(ItemFailure::io(path.clone(), &err)),
            }
        } else {
            let res = match fs::symlink_metadata(path) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                    remove_dir_recursive(path, progress)
                }
                Ok(_) => fs::remove_file(path),
                Err(err) => Err(err),
            };
            if let Err(err) = res {
                if err.kind() == io::ErrorKind::Interrupted {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned());
                    return (
                        Err(PlatformError::Stopped {
                            partial: name,
                            failed,
                        }),
                        None,
                    );
                }
                failed.push(ItemFailure::io(path.clone(), &err));
            }
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
        progress.work_done.fetch_add(1, Ordering::Relaxed);
    }
    let undo = (recycle && !put_backs.is_empty()).then_some(Undo::PutBack(put_backs));
    let res = if failed.is_empty() {
        Ok(OpOutcome::Done)
    } else {
        Err(PlatformError::Items { failed })
    };
    (res, undo)
}

fn remove_dir_recursive(dir: &Path, progress: &OpProgress) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        if progress.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            remove_dir_recursive(&path, progress)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    fs::remove_dir(dir)
}

fn run_copy_or_move(
    settled: &SettledOp,
    is_move: bool,
    progress: &Arc<OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let total_bytes = estimate_bytes(&settled.items, is_move);
    if total_bytes > 0 {
        progress.work_in_bytes.store(true, Ordering::Relaxed);
        progress.work_total.store(total_bytes, Ordering::Relaxed);
        progress.bytes_total.store(total_bytes, Ordering::Relaxed);
    } else {
        progress
            .work_total
            .store(settled.items.len() as u64, Ordering::Relaxed);
    }

    let mut created = Vec::new();
    let mut put_backs = Vec::new();
    let mut failed = Vec::new();

    for item in &settled.items {
        if progress.cancel.load(Ordering::Relaxed) {
            return finish_copy_or_move(is_move, created, put_backs, failed, true);
        }
        let target = match resolve_target(item) {
            Ok(t) => t,
            Err(err) => {
                failed.push(ItemFailure::io(item.source.clone(), &err));
                continue;
            }
        };

        // Ensure target does not silently overwrite an unplanned file.
        if item.landing != Landing::Duplicate {
            let found = read_found(&target);
            if !SettledOp::may_write(&settled.replaced, Some(&item.source), &target, found.as_ref())
            {
                failed.push(ItemFailure::new(
                    target,
                    FailReason::NameTaken,
                    "destination already exists".to_owned(),
                ));
                continue;
            }
            if found.is_some() && item.landing == Landing::Replaces {
                if let Err(err) = fs::remove_file(&target) {
                    failed.push(ItemFailure::io(target, &err));
                    continue;
                }
            }
        }

        if let Some(parent) = target.parent()
            && !parent.exists()
            && let Err(err) = fs::create_dir_all(parent)
        {
            failed.push(ItemFailure::io(target, &err));
            continue;
        }

        let res = if is_move {
            move_entry(&item.source, &target, progress)
        } else {
            copy_entry_recursive(&item.source, &target, progress)
        };

        match res {
            Ok(()) => {
                if is_move {
                    if let (Some(parent), Some(name)) =
                        (item.source.parent(), item.source.file_name())
                    {
                        put_backs.push(PutBack {
                            now: target.to_string_lossy().into_owned(),
                            parent: parent.to_path_buf(),
                            name: name.to_string_lossy().into_owned(),
                        });
                    }
                } else {
                    created.push(target);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                return finish_copy_or_move(is_move, created, put_backs, failed, true);
            }
            Err(err) => failed.push(ItemFailure::io(item.source.clone(), &err)),
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
        if total_bytes == 0 {
            progress.work_done.fetch_add(1, Ordering::Relaxed);
        }
    }

    if is_move {
        for dir in &settled.emptied {
            let _ = fs::remove_dir(dir);
        }
    }

    finish_copy_or_move(is_move, created, put_backs, failed, false)
}

fn finish_copy_or_move(
    is_move: bool,
    created: Vec<PathBuf>,
    put_backs: Vec<PutBack>,
    failed: Vec<ItemFailure>,
    cancelled: bool,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let undo = if is_move {
        (!put_backs.is_empty()).then_some(Undo::PutBack(put_backs))
    } else {
        (!created.is_empty()).then_some(Undo::Remove(created))
    };
    let res = if cancelled {
        if failed.is_empty() {
            Ok(OpOutcome::Cancelled)
        } else {
            Err(PlatformError::Stopped {
                partial: None,
                failed,
            })
        }
    } else if failed.is_empty() {
        Ok(OpOutcome::Done)
    } else {
        Err(PlatformError::Items { failed })
    };
    (res, undo)
}

fn resolve_target(item: &Placed) -> io::Result<PathBuf> {
    if let Some(target) = item.target() {
        return Ok(target);
    }
    // `Landing::Duplicate`: pick a unique copy name in `item.folder`.
    let name = item
        .source
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing file name"))?
        .to_string_lossy();
    let is_dir = fs::symlink_metadata(&item.source).is_ok_and(|m| m.is_dir());
    let (stem, ext) = if is_dir {
        (name.as_ref(), None)
    } else {
        match name.rfind('.') {
            Some(dot) if dot > 0 => (&name[..dot], Some(&name[dot + 1..])),
            _ => (name.as_ref(), None),
        }
    };
    for n in 1u32..100_000 {
        let candidate = match (n, ext) {
            (1, Some(e)) => format!("{stem} - Copy.{e}"),
            (1, None) => format!("{stem} - Copy"),
            (k, Some(e)) => format!("{stem} - Copy ({k}).{e}"),
            (k, None) => format!("{stem} - Copy ({k})"),
        };
        let path = item.folder.join(candidate);
        if fs::symlink_metadata(&path).is_err() {
            return Ok(path);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not pick unique duplicate name",
    ))
}

fn read_found(path: &Path) -> Option<Found> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Some(Found {
            is_dir: meta.is_dir() && !meta.file_type().is_symlink(),
            size: meta.len(),
            modified: meta.modified().ok(),
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some(Found::UNKNOWN),
    }
}

fn estimate_bytes(items: &[Placed], is_move: bool) -> u64 {
    let mut total = 0u64;
    let mut visited = 0usize;
    for item in items {
        if is_move && same_device(&item.source, &item.folder) {
            continue;
        }
        let mut stack = vec![item.source.clone()];
        while let Some(cur) = stack.pop() {
            visited += 1;
            if visited > 50_000 {
                return total;
            }
            let Ok(meta) = fs::symlink_metadata(&cur) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if let Ok(rd) = fs::read_dir(&cur) {
                    for e in rd.flatten() {
                        stack.push(e.path());
                    }
                }
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn same_device(src: &Path, dst_dir: &Path) -> bool {
    let Ok(sm) = fs::symlink_metadata(src) else {
        return false;
    };
    let Ok(dm) = fs::metadata(dst_dir) else {
        return false;
    };
    sm.dev() == dm.dev()
}

fn move_entry(src: &Path, dst: &Path, progress: &OpProgress) -> io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            copy_entry_recursive(src, dst, progress)?;
            let meta = fs::symlink_metadata(src)?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                remove_dir_recursive(src, progress)
            } else {
                fs::remove_file(src)
            }
        }
        Err(err) => Err(err),
    }
}

/// Copies a file, symlink, or directory tree from `src` to `dst`, reporting byte progress.
pub fn copy_entry_recursive(src: &Path, dst: &Path, progress: &OpProgress) -> io::Result<()> {
    let mut scratch = Vec::new();
    copy_entry_with_buf(src, dst, progress, &mut scratch)
}

fn copy_entry_with_buf(
    src: &Path,
    dst: &Path,
    progress: &OpProgress,
    buf: &mut Vec<u8>,
) -> io::Result<()> {
    if progress.cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        return symlink(target, dst);
    }
    if meta.is_dir() {
        fs::create_dir_all(dst)?;
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(meta.mode() & 0o7777));
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_src = entry.path();
            let child_dst = dst.join(entry.file_name());
            copy_entry_with_buf(&child_src, &child_dst, progress, buf)?;
        }
        preserve_mtime(dst, &meta);
        return Ok(());
    }
    copy_regular_file(src, dst, &meta, progress, buf)
}

fn copy_regular_file(
    src: &Path,
    dst: &Path,
    meta: &fs::Metadata,
    progress: &OpProgress,
    buf: &mut Vec<u8>,
) -> io::Result<()> {
    let mut in_file = File::open(src)?;
    let mut out_file = File::create(dst)?;
    let size = meta.len();

    // Fast path 1: instant Btrfs/XFS reflink (`FICLONE`).
    // SAFETY: both descriptors are open regular files; `FICLONE` expects the source fd as int.
    let cloned = unsafe { libc::ioctl(out_file.as_raw_fd(), FICLONE, in_file.as_raw_fd()) } == 0;
    if cloned {
        progress.bytes.fetch_add(size, Ordering::Relaxed);
        progress.work_done.fetch_add(size, Ordering::Relaxed);
    } else {
        // Fast path 2: kernel-space `copy_file_range` loop with buffered fallback.
        let mut use_cfr = true;
        loop {
            if progress.cancel.load(Ordering::Relaxed) {
                drop(out_file);
                let _ = fs::remove_file(dst);
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            if use_cfr {
                // SAFETY: both fds are open; null offsets mean kernel updates file positions.
                let n = unsafe {
                    libc::copy_file_range(
                        in_file.as_raw_fd(),
                        std::ptr::null_mut(),
                        out_file.as_raw_fd(),
                        std::ptr::null_mut(),
                        COPY_CHUNK,
                        0,
                    )
                };
                if n > 0 {
                    let copied = n as u64;
                    progress.bytes.fetch_add(copied, Ordering::Relaxed);
                    progress.work_done.fetch_add(copied, Ordering::Relaxed);
                    continue;
                }
                if n == 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                if matches!(
                    err.raw_os_error(),
                    Some(libc::EXDEV | libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
                ) {
                    use_cfr = false;
                } else {
                    drop(out_file);
                    let _ = fs::remove_file(dst);
                    return Err(err);
                }
            }
            if buf.is_empty() {
                buf.resize(COPY_CHUNK, 0);
            }
            let n = in_file.read(buf)?;
            if n == 0 {
                break;
            }
            out_file.write_all(&buf[..n])?;
            let copied = n as u64;
            progress.bytes.fetch_add(copied, Ordering::Relaxed);
            progress.work_done.fetch_add(copied, Ordering::Relaxed);
        }
    }

    let _ = out_file.set_permissions(fs::Permissions::from_mode(meta.mode() & 0o7777));
    drop(out_file);
    preserve_mtime(dst, meta);
    Ok(())
}

fn preserve_mtime(dst: &Path, meta: &fs::Metadata) {
    let Ok(cpath) = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(dst.as_os_str()))
    else {
        return;
    };
    let times = [
        libc::timespec {
            tv_sec: meta.atime(),
            tv_nsec: meta.atime_nsec(),
        },
        libc::timespec {
            tv_sec: meta.mtime(),
            tv_nsec: meta.mtime_nsec(),
        },
    ];
    // SAFETY: `AT_FDCWD`, NUL-terminated `cpath`, and a 2-element `timespec` array.
    let _ = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) };
}
