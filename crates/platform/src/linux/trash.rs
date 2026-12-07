//! FreeDesktop Trash Specification 1.0 implementation (`$XDG_DATA_HOME/Trash` and per-mount
//! `.Trash-$UID`).

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};

use crate::error::PlatformError;
use crate::linux::drives;
use crate::linux::fileops;
use crate::linux::time;
use crate::types::{ItemFailure, OpOutcome, OpProgress, PutBack, RecycledItem};

/// Percent-encoding set for FreeDesktop `.trashinfo` `Path=` lines (keeps `/` unescaped).
const TRASH_PATH_ENCODE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'%')
    .add(b'#')
    .add(b'?')
    .add(b'\n')
    .add(b'\r');

/// Current user's home trash directory (`$XDG_DATA_HOME/Trash` or `~/.local/share/Trash`).
#[must_use]
pub fn home_trash_dir() -> Option<PathBuf> {
    crate::paths::local_root().map(|r| r.join("Trash"))
}

/// Returns the trash root for `path` (home trash if on the same device, otherwise mount-local
/// `.Trash-$UID` falling back to home trash).
fn trash_dir_for(path: &Path) -> io::Result<(PathBuf, Option<PathBuf>)> {
    let home_trash = home_trash_dir().ok_or_else(|| io::Error::other("cannot locate home trash"))?;
    let home_parent = home_trash.parent().unwrap_or(&home_trash);
    let _ = fs::create_dir_all(home_parent);
    let home_dev = fs::metadata(home_parent).ok().map(|m| m.dev());
    let src_dev = fs::symlink_metadata(path).ok().map(|m| m.dev());
    if src_dev.is_some() && src_dev == home_dev {
        ensure_trash_subdirs(&home_trash)?;
        return Ok((home_trash, None));
    }
    if let Some(mount) = drives::mount_for(path)
        && mount.mount_point != Path::new("/")
    {
        // SAFETY: `getuid` has no preconditions.
        let uid = unsafe { libc::getuid() };
        let mount_trash = mount.mount_point.join(format!(".Trash-{uid}"));
        if ensure_trash_subdirs(&mount_trash).is_ok() {
            return Ok((mount_trash, Some(mount.mount_point)));
        }
    }
    ensure_trash_subdirs(&home_trash)?;
    Ok((home_trash, None))
}

fn ensure_trash_subdirs(trash: &Path) -> io::Result<()> {
    fs::create_dir_all(trash.join("files"))?;
    fs::create_dir_all(trash.join("info"))?;
    Ok(())
}

/// Whether `path` can be moved to a FreeDesktop Trash folder.
#[must_use]
pub fn has_trash(path: &Path) -> bool {
    if arke_core::remote::is_remote(path) {
        return false;
    }
    drives::mount_for(path).is_some_and(|m| !m.is_pseudo() && !m.is_optical())
}

/// Moves one item into the FreeDesktop Trash, returning its [`PutBack`] undo record.
pub fn trash_item(path: &Path) -> Result<PutBack, io::Error> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let parent = abs
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cannot trash root"))?
        .to_path_buf();
    let orig_name = abs
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing file name"))?
        .to_string_lossy()
        .into_owned();

    let (trash_dir, mount_root) = trash_dir_for(&abs)?;
    let info_dir = trash_dir.join("info");
    let files_dir = trash_dir.join("files");

    // Path stored in `.trashinfo`: relative to mount root for external trashes, absolute for home.
    let recorded_path = match &mount_root {
        Some(mp) => abs.strip_prefix(mp).unwrap_or(&abs),
        None => abs.as_path(),
    };
    let encoded_path = encode_trash_path(recorded_path);
    let deletion_date = time::format_trash_date(SystemTime::now());
    let info_body = format!("[Trash Info]\nPath={encoded_path}\nDeletionDate={deletion_date}\n");

    // Atomically claim a unique `.trashinfo` slot using `create_new(true)`.
    let (slot_name, info_path) = claim_trash_slot(&info_dir, &orig_name, &info_body)?;
    let dest = files_dir.join(&slot_name);

    if let Err(err) = fs::rename(&abs, &dest) {
        if err.raw_os_error() == Some(libc::EXDEV) {
            if let Err(copy_err) = copy_and_remove(&abs, &dest) {
                let _ = fs::remove_file(&info_path);
                return Err(copy_err);
            }
        } else {
            let _ = fs::remove_file(&info_path);
            return Err(err);
        }
    }

    Ok(PutBack {
        now: dest.to_string_lossy().into_owned(),
        parent,
        name: orig_name,
    })
}

fn encode_trash_path(path: &Path) -> String {
    match path.to_str() {
        Some(s) => utf8_percent_encode(s, TRASH_PATH_ENCODE).to_string(),
        None => percent_encoding::percent_encode(path.as_os_str().as_bytes(), TRASH_PATH_ENCODE)
            .to_string(),
    }
}

fn claim_trash_slot(
    info_dir: &Path,
    orig_name: &str,
    body: &str,
) -> io::Result<(String, PathBuf)> {
    let (stem, ext) = split_stem_ext(orig_name);
    for n in 0u32..100_000 {
        let candidate = if n == 0 {
            orig_name.to_owned()
        } else if let Some(ext) = ext {
            format!("{stem}.{n}.{ext}")
        } else {
            format!("{orig_name}.{n}")
        };
        let info_path = info_dir.join(format!("{candidate}.trashinfo"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&info_path)
        {
            Ok(mut f) => {
                f.write_all(body.as_bytes())?;
                f.sync_all()?;
                return Ok((candidate, info_path));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate trash slot",
    ))
}

fn split_stem_ext(name: &str) -> (&str, Option<&str>) {
    match name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => (&name[..dot], Some(&name[dot + 1..])),
        _ => (name, None),
    }
}

fn copy_and_remove(src: &Path, dst: &Path) -> io::Result<()> {
    let progress = std::sync::Arc::new(OpProgress::default());
    fileops::copy_entry_recursive(src, dst, &progress)?;
    let meta = fs::symlink_metadata(src)?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(src)
    } else {
        fs::remove_file(src)
    }
}

/// Discovers all FreeDesktop trash directories (home + mounted external `.Trash-$UID`).
fn all_trash_dirs() -> Vec<(PathBuf, Option<PathBuf>)> {
    let mut dirs = Vec::new();
    if let Some(home) = home_trash_dir()
        && home.join("info").is_dir()
    {
        dirs.push((home, None));
    }
    // SAFETY: `getuid` has no preconditions.
    let uid = unsafe { libc::getuid() };
    for m in drives::read_mounts() {
        if !m.is_user_visible() || m.mount_point == Path::new("/") {
            continue;
        }
        let candidate = m.mount_point.join(format!(".Trash-{uid}"));
        if candidate.join("info").is_dir() && !dirs.iter().any(|(d, _)| d == &candidate) {
            dirs.push((candidate, Some(m.mount_point)));
        }
    }
    dirs
}

/// Lists all items across FreeDesktop trashes, streaming them in small batches to `found`.
pub fn list_trash(found: &mut dyn FnMut(Vec<RecycledItem>) -> bool) -> Result<(), PlatformError> {
    const BATCH: usize = 64;
    let mut batch = Vec::with_capacity(BATCH);
    for (trash_dir, mount_root) in all_trash_dirs() {
        let info_dir = trash_dir.join("info");
        let files_dir = trash_dir.join("files");
        let Ok(entries) = fs::read_dir(&info_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let info_path = entry.path();
            let Some(fname) = info_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(slot) = fname.strip_suffix(".trashinfo") else {
                continue;
            };
            let file_path = files_dir.join(slot);
            let Ok(meta) = fs::symlink_metadata(&file_path) else {
                continue;
            };
            let Ok(text) = fs::read_to_string(&info_path) else {
                continue;
            };
            let Some((orig_path, deleted)) = parse_trashinfo(&text, mount_root.as_deref()) else {
                continue;
            };
            let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
            let size = if is_dir {
                dir_size_quick(&file_path)
            } else {
                meta.len()
            };
            let name = orig_path
                .file_name()
                .map_or_else(|| slot.to_owned(), |n| n.to_string_lossy().into_owned());
            let from = orig_path.parent().map_or_else(PathBuf::new, Path::to_path_buf);
            batch.push(RecycledItem {
                now: file_path.to_string_lossy().into_owned(),
                name,
                from,
                deleted,
                size,
                is_dir,
            });
            if batch.len() >= BATCH {
                if !found(std::mem::take(&mut batch)) {
                    return Ok(());
                }
            }
        }
    }
    if !batch.is_empty() {
        let _ = found(batch);
    }
    Ok(())
}

pub(crate) fn parse_trashinfo(
    text: &str,
    mount_root: Option<&Path>,
) -> Option<(PathBuf, Option<SystemTime>)> {
    let mut in_section = false;
    let mut raw_path = None;
    let mut deleted = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_section = trimmed == "[Trash Info]";
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(p) = trimmed.strip_prefix("Path=") {
            raw_path = Some(p);
        } else if let Some(d) = trimmed.strip_prefix("DeletionDate=") {
            deleted = time::parse_trash_date(d);
        }
    }
    let decoded = percent_decode_str(raw_path?).decode_utf8_lossy();
    let path = PathBuf::from(decoded.as_ref());
    let full = if path.is_absolute() {
        path
    } else if let Some(mp) = mount_root {
        mp.join(path)
    } else {
        path
    };
    Some((full, deleted))
}

fn dir_size_quick(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    let mut visited = 0usize;
    while let Some(cur) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            visited += 1;
            if visited > 50_000 {
                return total;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// Returns the `.trashinfo` path corresponding to a `files/<slot>` path, if it is inside a Trash.
pub fn info_path_for(trashed_file: &Path) -> Option<PathBuf> {
    let files_dir = trashed_file.parent()?;
    if files_dir.file_name()?.to_str()? != "files" {
        return None;
    }
    let trash_dir = files_dir.parent()?;
    let slot = trashed_file.file_name()?.to_str()?;
    Some(trash_dir.join("info").join(format!("{slot}.trashinfo")))
}

/// Restores one [`PutBack`] item (either a trashed file or a moved/renamed file).
pub fn put_back(item: &PutBack) -> Result<(), PlatformError> {
    let src = PathBuf::from(&item.now);
    if fs::symlink_metadata(&src).is_err() {
        return Err(PlatformError::Missing {
            name: item.name.clone(),
        });
    }
    fs::create_dir_all(&item.parent)?;
    let target = item.parent.join(&item.name);
    if fs::symlink_metadata(&target).is_ok() {
        return Err(PlatformError::Items {
            failed: vec![ItemFailure::new(
                target,
                arke_core::failure::FailReason::NameTaken,
                "target already exists".to_owned(),
            )],
        });
    }
    if let Err(err) = fs::rename(&src, &target) {
        if err.raw_os_error() == Some(libc::EXDEV) {
            copy_and_remove(&src, &target)?;
        } else {
            return Err(PlatformError::Io(err));
        }
    }
    if let Some(info) = info_path_for(&src) {
        let _ = fs::remove_file(info);
    }
    Ok(())
}

/// Permanently deletes `items` from Trash (both data and `.trashinfo`).
pub fn purge_items(items: &[RecycledItem], progress: &OpProgress) -> Result<OpOutcome, PlatformError> {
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
        let path = PathBuf::from(&item.now);
        let res = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => fs::remove_dir_all(&path),
            Ok(_) => fs::remove_file(&path),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
        match res {
            Ok(()) => {
                if let Some(info) = info_path_for(&path) {
                    let _ = fs::remove_file(info);
                }
            }
            Err(err) => failed.push(ItemFailure::io(path, &err)),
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
