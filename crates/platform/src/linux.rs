//! Linux operating system layer for Arke (Arch Linux / Wayland / Hyprland / FreeDesktop).

use std::ffi::{OsStr, OsString};
use std::time::Duration;

pub mod clipboard;
pub(crate) mod dbus;
pub mod desktop;
pub mod drives;
pub mod elevate;
pub mod fileops;
pub mod http;
pub mod icons;
pub mod media;
pub mod mtp;
pub mod open;
pub mod pdf;
pub mod picker;
pub mod portal;
pub mod portal_chooser;
pub mod process;
pub mod recent;
pub mod takeover;
pub mod time;
pub mod trash;
pub mod tray;
pub mod video;

/// UI language tag (`ARKE_LANG`, else `LC_ALL` / `LC_MESSAGES` / `LANG`, normalized to BCP-47).
#[must_use]
pub fn ui_locale() -> String {
    if let Ok(v) = std::env::var("ARKE_LANG")
        && !v.trim().is_empty()
    {
        return v.trim().to_owned();
    }
    let raw = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()));
    let Some(raw) = raw else {
        return "en".to_owned();
    };
    normalize_posix_locale(&raw)
}

/// Full user locale name (e.g. `zh-CN`, `en-US`).
#[must_use]
pub fn user_locale_name() -> String {
    let loc = ui_locale();
    if loc == "en" {
        "en-US".to_owned()
    } else {
        loc
    }
}

/// System display language tag when recognizable.
#[must_use]
pub fn system_display_locale() -> Option<&'static str> {
    let loc = ui_locale().to_ascii_lowercase();
    if loc.starts_with("zh-tw") || loc.starts_with("zh-hk") || loc.starts_with("zh-hant") {
        Some("zh-TW")
    } else if loc.starts_with("zh") {
        Some("zh-CN")
    } else if loc.starts_with("ja") {
        Some("ja")
    } else if loc.starts_with("de") {
        Some("de")
    } else if loc.starts_with("es") {
        Some("es")
    } else if loc.starts_with("pt") {
        Some("pt-BR")
    } else if loc.starts_with("en") {
        Some("en")
    } else {
        None
    }
}

/// Text shaping locale for `ui` language.
#[must_use]
pub fn text_locale(ui: &str, _system: &str) -> Option<&'static str> {
    match ui {
        "zh-CN" => Some("zh-CN"),
        "zh-TW" => Some("zh-TW"),
        "ja" => Some("ja-JP"),
        "de" => Some("de-DE"),
        "es" => Some("es-ES"),
        "pt-BR" => Some("pt-BR"),
        "en" => Some("en-US"),
        _ => None,
    }
}

fn normalize_posix_locale(raw: &str) -> String {
    // `zh_CN.UTF-8` -> `zh-CN`, `C` / `POSIX` -> `en`.
    let base = raw.split(['.', '@']).next().unwrap_or("").trim();
    if base.is_empty() || base.eq_ignore_ascii_case("C") || base.eq_ignore_ascii_case("POSIX") {
        return "en".to_owned();
    }
    base.replace('_', "-")
}

/// Standard desktop double-click interval (400 ms).
#[must_use]
pub const fn double_click_time() -> Duration {
    Duration::from_millis(400)
}

/// Standard hover delay (400 ms).
#[must_use]
pub const fn mouse_hover_time() -> Duration {
    Duration::from_millis(400)
}

/// Encodes `s` as UTF-16 units for the IPC wire format (`instance.rs`).
#[must_use]
pub fn os_str_to_wide(s: &OsStr) -> Vec<u16> {
    s.to_string_lossy().encode_utf16().collect()
}

/// Decodes UTF-16 units back to an `OsString`.
#[must_use]
pub fn os_string_from_wide(units: &[u16]) -> OsString {
    OsString::from(String::from_utf16_lossy(units))
}

/// Joins process arguments into a command line string.
#[must_use]
pub fn raw_command_line() -> String {
    std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Releases cached Linux desktop/icon/MIME lookup maps and trims freed heap pages back to the OS.
pub fn release_caches() {
    desktop::clear_cache();
    icons::clear_caches();
    process::trim_memory();
}

/// Whether the desktop session is shutting down.
#[must_use]
pub const fn shutting_down() -> bool {
    false
}

/// Expands leading `~` and `$VAR` / `${VAR}` references in path bar input.
#[must_use]
pub fn expand_env(input: &str) -> String {
    let trimmed = input.trim();
    let with_home = if trimmed == "~" {
        crate::paths::home_dir()
            .map_or_else(|| trimmed.to_owned(), |h| h.to_string_lossy().into_owned())
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        crate::paths::home_dir().map_or_else(
            || trimmed.to_owned(),
            |h| format!("{}/{rest}", h.to_string_lossy()),
        )
    } else {
        trimmed.to_owned()
    };

    if !with_home.contains('$') {
        return with_home;
    }

    let mut out = String::with_capacity(with_home.len());
    let mut chars = with_home.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        let mut name = String::new();
        let braced = chars.peek() == Some(&'{');
        if braced {
            chars.next();
            while let Some(&ch) = chars.peek() {
                chars.next();
                if ch == '}' {
                    break;
                }
                name.push(ch);
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    name.push(ch);
                    chars.next();
                } else {
                    break;
                }
            }
        }
        if name.is_empty() {
            out.push('$');
        } else if let Ok(val) = std::env::var(&name) {
            out.push_str(&val);
        } else if braced {
            out.push_str(&format!("${{{name}}}"));
        } else {
            out.push('$');
            out.push_str(&name);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::types::{FileOp, Landing, OpOutcome, OpProgress, Placed, SettledOp, Undo};

    #[test]
    fn posix_locales_normalize_to_bcp47() {
        assert_eq!(normalize_posix_locale("zh_CN.UTF-8"), "zh-CN");
        assert_eq!(normalize_posix_locale("en_US.UTF-8"), "en-US");
        assert_eq!(normalize_posix_locale("sr_RS@latin"), "sr-RS");
        assert_eq!(normalize_posix_locale("C"), "en");
        assert_eq!(normalize_posix_locale("POSIX"), "en");
        assert_eq!(normalize_posix_locale(""), "en");
    }

    #[test]
    fn wide_round_trips_unicode_paths() {
        let s = OsStr::new("/home/lis/文档/test file.txt");
        let w = os_str_to_wide(s);
        assert_eq!(os_string_from_wide(&w), s);
    }

    #[test]
    fn linux_mounts_include_root_and_report_space() {
        let mounts = drives::read_mounts();
        assert!(
            mounts.iter().any(|m| m.mount_point == Path::new("/")),
            "expected root mount in /proc/self/mountinfo"
        );
        let space = drives::disk_space(Path::new("/"));
        assert!(space.is_some());
        let (free, total) = space.unwrap_or((0, 0));
        assert!(total > 0 && free <= total);
    }

    #[test]
    fn subpath_bind_mounts_are_hidden_from_drives() {
        let partition = drives::MountEntry {
            mount_point: PathBuf::from("/mnt/windows_d"),
            fs_type: "fuseblk".to_owned(),
            source: "/dev/nvme1n1p3".to_owned(),
            fs_root: "/".to_owned(),
        };
        let subpath_bind = drives::MountEntry {
            mount_point: PathBuf::from("/mnt/tools"),
            fs_type: "fuseblk".to_owned(),
            source: "/dev/nvme1n1p3".to_owned(),
            fs_root: "/tools".to_owned(),
        };
        let btrfs_home = drives::MountEntry {
            mount_point: PathBuf::from("/home"),
            fs_type: "btrfs".to_owned(),
            source: "/dev/nvme0n1p2".to_owned(),
            fs_root: "/@home".to_owned(),
        };
        assert!(partition.is_user_visible());
        assert!(!subpath_bind.is_user_visible());
        assert!(btrfs_home.is_user_visible());
    }

    #[test]
    fn time_formats_and_round_trips_trash_dates() {
        let ts = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let formatted = time::format_time(ts);
        assert!(formatted.len() >= 10);
        let parts = time::local_parts(ts);
        assert!(parts.is_some());
        let iso = time::format_trash_date(ts);
        assert!(iso.contains('T') && iso.len() == 19);
        let parsed = time::parse_trash_date(&iso);
        assert!(parsed.is_some());
        let diff = parsed
            .and_then(|p| {
                p.duration_since(ts)
                    .ok()
                    .or_else(|| ts.duration_since(p).ok())
            })
            .unwrap_or(Duration::from_secs(999));
        assert!(diff <= Duration::from_secs(1));
    }

    #[test]
    fn fileops_copy_move_rename_symlink_and_undo() {
        let tmp = tempfile::tempdir().ok();
        let Some(tmp) = tmp else {
            return;
        };
        let src_dir = tmp.path().join("src");
        let dst_dir = tmp.path().join("dst");
        assert!(fs::create_dir_all(src_dir.join("nested")).is_ok());
        assert!(fs::create_dir_all(&dst_dir).is_ok());

        let file_a = src_dir.join("a.txt");
        let nested_b = src_dir.join("nested").join("b.txt");
        let link_c = src_dir.join("link_a");
        assert!(fs::write(&file_a, b"hello linux").is_ok());
        assert!(fs::write(&nested_b, b"nested payload").is_ok());
        assert!(symlink(&file_a, &link_c).is_ok());

        // Copy file, folder, and symlink with undo tracking.
        let progress = Arc::new(OpProgress::default());
        let copy_op = SettledOp::unchecked(FileOp::Copy {
            sources: vec![file_a.clone(), src_dir.join("nested"), link_c.clone()],
            dest: dst_dir.clone(),
        });
        let (res, undo) = fileops::file_op_settled(&copy_op, &progress);
        assert_eq!(res.ok(), Some(OpOutcome::Done));
        assert_eq!(
            fs::read(dst_dir.join("a.txt")).ok().as_deref(),
            Some(&b"hello linux"[..])
        );
        assert_eq!(
            fs::read(dst_dir.join("nested").join("b.txt")).ok().as_deref(),
            Some(&b"nested payload"[..])
        );
        assert!(
            fs::symlink_metadata(dst_dir.join("link_a"))
                .is_ok_and(|m| m.file_type().is_symlink())
        );

        // Undo the copy removes the copies.
        assert!(undo.is_some());
        if let Some(u) = undo {
            assert!(matches!(u, Undo::Remove(_)));
            assert_eq!(
                fileops::undo_tracked(&u, &progress).ok(),
                Some(OpOutcome::Done)
            );
            assert!(!dst_dir.join("a.txt").exists());
            assert!(!dst_dir.join("nested").exists());
        }

        // Rename and undo rename.
        let rename_op = SettledOp::unchecked(FileOp::Rename {
            path: file_a.clone(),
            new_name: "renamed.txt".to_owned(),
        });
        let (res, undo) = fileops::file_op_settled(&rename_op, &progress);
        assert_eq!(res.ok(), Some(OpOutcome::Done));
        assert!(src_dir.join("renamed.txt").exists());
        assert!(!file_a.exists());
        if let Some(u) = undo {
            assert!(matches!(u, Undo::PutBack(_)));
            assert_eq!(
                fileops::undo_tracked(&u, &progress).ok(),
                Some(OpOutcome::Done)
            );
            assert!(file_a.exists());
        }

        // Move with explicit rename landing.
        let move_op = SettledOp {
            op: FileOp::Move {
                sources: vec![file_a.clone()],
                dest: dst_dir.clone(),
            },
            items: vec![Placed {
                source: file_a.clone(),
                folder: dst_dir.clone(),
                landing: Landing::Renamed("moved_a.txt".to_owned()),
            }],
            replaced: Vec::new(),
            drop_properties: false,
            emptied: Vec::new(),
        };
        let (res, undo) = fileops::file_op_settled(&move_op, &progress);
        assert_eq!(res.ok(), Some(OpOutcome::Done));
        assert!(dst_dir.join("moved_a.txt").exists());
        assert!(!file_a.exists());
        if let Some(u) = undo {
            assert!(matches!(u, Undo::PutBack(_)));
            assert_eq!(
                fileops::undo_tracked(&u, &progress).ok(),
                Some(OpOutcome::Done)
            );
            assert!(file_a.exists());
        }

        // Permanent delete.
        let del = FileOp::Delete {
            paths: vec![file_a.clone()],
            recycle: false,
        };
        assert_eq!(fileops::file_op(&del).ok(), Some(OpOutcome::Done));
        assert!(!file_a.exists());
    }

    #[test]
    fn desktop_mime_and_icons_work_on_arch() {
        assert_eq!(
            desktop::mime_for_extension("pdf").as_deref(),
            Some("application/pdf")
        );
        assert_eq!(
            desktop::mime_for_extension(".png").as_deref(),
            Some("image/png")
        );
        assert!(icons::registered_type_name(".pdf").is_some());
        assert!(process::memory_use().is_some_and(|(rss, ..)| rss > 0));
        assert!(process::process_running(std::process::id()));
        assert!(process::process_exe(std::process::id()).is_some());
        let _ = SystemTime::now();
    }

    #[test]
    fn trashinfo_desktop_exec_xbel_and_expand_env_parse_cleanly() {
        let info = "[Trash Info]\nPath=/home/lis/My%20Doc.txt\nDeletionDate=2026-04-14T12:30:45\n";
        let parsed = trash::parse_trashinfo(info, None);
        assert!(parsed.is_some());
        if let Some((path, deleted)) = parsed {
            assert_eq!(path, Path::new("/home/lis/My Doc.txt"));
            assert!(deleted.is_some());
        }
        let rel = "[Trash Info]\nPath=sub/file%201.bin\nDeletionDate=2026-04-14T12:30:45\n";
        let parsed_rel = trash::parse_trashinfo(rel, Some(Path::new("/mnt/data")));
        assert_eq!(
            parsed_rel.map(|(p, _)| p),
            Some(std::path::PathBuf::from("/mnt/data/sub/file 1.bin"))
        );

        assert_eq!(
            desktop::split_exec(r#""/usr/bin/my editor" --new-window %U"#),
            vec!["/usr/bin/my editor", "--new-window", "%U"]
        );

        assert!(recent::parse_iso8601("2026-04-14T12:00:00Z").is_some());

        let home = crate::paths::home_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !home.is_empty() {
            assert_eq!(expand_env("~"), home);
            assert_eq!(expand_env("~/Downloads"), format!("{home}/Downloads"));
        }
        if let Ok(user) = std::env::var("USER") {
            assert_eq!(expand_env("/tmp/$USER/test"), format!("/tmp/{user}/test"));
            assert_eq!(expand_env("/tmp/${USER}_dir"), format!("/tmp/{user}_dir"));
        }
        assert_eq!(expand_env("/plain/path"), "/plain/path");
        assert_eq!(expand_env("$ARKE_UNSET_VAR_XYZ"), "$ARKE_UNSET_VAR_XYZ");
    }
}
