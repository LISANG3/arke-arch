//! Linux implementation of [`crate::shell::Shell`], delegating OS operations to
//! `arke_platform::linux`.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use arke_platform::linux::{clipboard, desktop, drives, fileops, icons, media, open, pdf, picker, recent, time, trash};
use rust_i18n::t;

use crate::shell::{
    ATTR_READONLY, ClipboardFiles, FileDetails, FileOp, KnownFolder, OpOutcome, OpProgress,
    PdfRender, PickRequest, Place, PlaceKind, RecycledItem, SettledOp, Shell, ShellError,
    ShellMenu, Undo, VolumeInfo, WindowRef,
};

/// Real Linux shell implementation.
#[derive(Default)]
pub(crate) struct LinuxShell;

impl Shell for LinuxShell {
    fn file_details(&self, path: &Path) -> FileDetails {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return FileDetails::default();
        };
        let accessed = meta.accessed().ok();
        let size_on_disk = if meta.is_file() {
            Some(meta.blocks().saturating_mul(512))
        } else {
            None
        };
        FileDetails {
            accessed,
            size_on_disk,
        }
    }

    fn set_attributes(&self, paths: &[PathBuf], set: u32, clear: u32) -> Result<(), ShellError> {
        for path in paths {
            let meta = fs::metadata(path)?;
            let mut mode = meta.permissions().mode();
            if set & ATTR_READONLY != 0 {
                mode &= !0o222;
            }
            if clear & ATTR_READONLY != 0 {
                mode |= 0o200;
            }
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    fn default_app(&self, path: &Path) -> Option<String> {
        desktop::default_app_name(path)
    }

    fn volume_info(&self, root: &Path) -> Option<VolumeInfo> {
        drives::volume_info(root)
    }

    fn load_places(&self) -> Vec<Place> {
        let mut places = Vec::new();
        let xdg = drives::xdg_user_dirs();
        let push_folder =
            |list: &mut Vec<Place>, path: Option<PathBuf>, kind: KnownFolder, label: String| {
                if let Some(p) = path {
                    list.push(Place {
                        label,
                        path: p,
                        kind: PlaceKind::Folder(kind),
                    });
                }
            };
        push_folder(
            &mut places,
            xdg.home,
            KnownFolder::Profile,
            t!("place.profile").into_owned(),
        );
        push_folder(
            &mut places,
            xdg.desktop,
            KnownFolder::Desktop,
            t!("place.desktop").into_owned(),
        );
        push_folder(
            &mut places,
            xdg.downloads,
            KnownFolder::Downloads,
            t!("place.downloads").into_owned(),
        );
        push_folder(
            &mut places,
            xdg.documents,
            KnownFolder::Documents,
            t!("place.documents").into_owned(),
        );
        push_folder(
            &mut places,
            xdg.pictures,
            KnownFolder::Pictures,
            t!("place.pictures").into_owned(),
        );
        push_folder(
            &mut places,
            xdg.music,
            KnownFolder::Music,
            t!("place.music").into_owned(),
        );
        push_folder(
            &mut places,
            xdg.videos,
            KnownFolder::Videos,
            t!("place.videos").into_owned(),
        );

        let labels = drives::block_labels();
        let mut seen_mounts = Vec::new();
        let mut seen_block_roots: Vec<(PathBuf, String)> = Vec::new();
        for m in drives::read_mounts() {
            if !m.is_user_visible() {
                continue;
            }
            if seen_mounts.contains(&m.mount_point) {
                continue;
            }
            if m.source.starts_with("/dev/") {
                let key = (
                    std::fs::canonicalize(&m.source).unwrap_or_else(|_| PathBuf::from(&m.source)),
                    m.fs_root.clone(),
                );
                if seen_block_roots.contains(&key) {
                    continue;
                }
                seen_block_roots.push(key);
            }
            seen_mounts.push(m.mount_point.clone());
            let remote = m.is_network();
            let space = if remote {
                None
            } else {
                drives::disk_space(&m.mount_point)
            };
            let label = drives::mount_label(&m, &labels);
            places.push(Place {
                label,
                path: m.mount_point,
                kind: PlaceKind::Drive { remote, space },
            });
        }
        places
    }

    fn disk_spaces(&self, roots: &[PathBuf]) -> Vec<(PathBuf, (u64, u64))> {
        drives::disk_spaces(roots)
    }

    fn open(&self, path: &Path, _sort: Option<arke_core::SortSpec>) -> Result<(), ShellError> {
        open::open(path).map_err(ShellError::from)
    }

    fn open_many(
        &self,
        paths: &[PathBuf],
        _sort: Option<arke_core::SortSpec>,
    ) -> Vec<(PathBuf, ShellError)> {
        open::open_many(paths)
            .into_iter()
            .map(|(p, e)| (p, ShellError::from(e)))
            .collect()
    }

    fn expand_env(&self, input: &str) -> String {
        arke_platform::linux::expand_env(input)
    }

    fn format_time(&self, time: SystemTime) -> String {
        time::format_time(time)
    }

    fn format_time_short(&self, time: SystemTime) -> String {
        time::format_time_short(time, "", &t!("time.yesterday"))
    }

    fn local_parts(&self, time: SystemTime) -> Option<[u16; 6]> {
        time::local_parts(time)
    }

    fn file_op(&self, op: &FileOp, _owner: Option<WindowRef>) -> Result<OpOutcome, ShellError> {
        fileops::file_op(op).map_err(ShellError::from)
    }

    fn file_op_undoable(
        &self,
        op: &FileOp,
        _owner: Option<WindowRef>,
    ) -> (Result<OpOutcome, ShellError>, Option<Undo>) {
        let progress = Arc::new(OpProgress::default());
        let settled = SettledOp::unchecked(op.clone());
        let (res, undo) = fileops::file_op_settled(&settled, &progress);
        (res.map_err(ShellError::from), undo)
    }

    fn file_op_tracked(
        &self,
        op: &FileOp,
        _owner: Option<WindowRef>,
        progress: &Arc<OpProgress>,
    ) -> (Result<OpOutcome, ShellError>, Option<Undo>) {
        let settled = SettledOp::unchecked(op.clone());
        let (res, undo) = fileops::file_op_settled(&settled, progress);
        (res.map_err(ShellError::from), undo)
    }

    fn file_op_settled(
        &self,
        op: &SettledOp,
        _owner: Option<WindowRef>,
        progress: &Arc<OpProgress>,
    ) -> (Result<OpOutcome, ShellError>, Option<Undo>) {
        let (res, undo) = fileops::file_op_settled(op, progress);
        (res.map_err(ShellError::from), undo)
    }

    fn can_elevate(&self, paths: &[PathBuf]) -> bool {
        arke_platform::linux::elevate::can_elevate(paths)
    }

    fn file_op_elevated(
        &self,
        op: &SettledOp,
        _owner: Option<WindowRef>,
        progress: &Arc<OpProgress>,
    ) -> Result<OpOutcome, ShellError> {
        debug_assert!(
            !arke_core::fs::is_ui_thread(),
            "file_op_elevated must not run on the UI thread"
        );
        arke_platform::linux::elevate::perform_elevated(op, progress).map_err(ShellError::from)
    }

    fn undo(&self, undo: &Undo, _owner: Option<WindowRef>) -> Result<OpOutcome, ShellError> {
        let progress = Arc::new(OpProgress::default());
        fileops::undo_tracked(undo, &progress).map_err(ShellError::from)
    }

    fn undo_tracked(
        &self,
        undo: &Undo,
        _owner: Option<WindowRef>,
        progress: &Arc<OpProgress>,
    ) -> Result<OpOutcome, ShellError> {
        fileops::undo_tracked(undo, progress).map_err(ShellError::from)
    }

    fn has_recycle_bin(&self, path: &Path) -> bool {
        trash::has_trash(path)
    }

    fn recycle_bin(
        &self,
        found: &mut dyn FnMut(Vec<RecycledItem>) -> bool,
    ) -> Result<(), ShellError> {
        trash::list_trash(found).map_err(ShellError::from)
    }

    fn recycle_purge(
        &self,
        items: &[RecycledItem],
        progress: &OpProgress,
    ) -> Result<OpOutcome, ShellError> {
        trash::purge_items(items, progress).map_err(ShellError::from)
    }

    fn set_clipboard_files(&self, files: &ClipboardFiles) -> Result<u32, ShellError> {
        clipboard::set_clipboard_files(files).map_err(ShellError::from)
    }

    fn clipboard_files(&self) -> Result<Option<(ClipboardFiles, u32)>, ShellError> {
        clipboard::clipboard_files().map_err(ShellError::from)
    }

    fn clear_clipboard_if(&self, seq: u32) {
        clipboard::clear_clipboard_if(seq);
    }

    fn clipboard_seq(&self) -> u32 {
        clipboard::clipboard_seq()
    }

    fn clipboard_has_files(&self) -> bool {
        clipboard::clipboard_has_files()
    }

    fn set_clipboard_text(&self, text: &str) -> Result<(), ShellError> {
        clipboard::set_clipboard_text(text).map_err(ShellError::from)
    }

    fn is_local_disk(&self, path: &Path) -> bool {
        drives::is_local_disk(path)
    }

    fn is_fixed_disk(&self, path: &Path) -> bool {
        drives::is_fixed_disk(path)
    }

    fn solid_state(&self, path: &Path) -> bool {
        drives::solid_state(path)
    }

    fn is_ejectable(&self, root: &Path) -> bool {
        drives::is_ejectable(root)
    }

    fn is_optical(&self, root: &Path) -> bool {
        drives::is_optical(root)
    }

    fn eject_drive(&self, root: &Path) -> Result<(), ShellError> {
        drives::eject_drive(root).map_err(ShellError::from)
    }

    fn file_icon(&self, path: &Path, size: u32) -> Option<arke_core::thumbs::Thumbnail> {
        icons::file_icon(path, size)
    }

    fn type_icon(&self, ext: &str, px: u32) -> Option<arke_core::thumbs::Thumbnail> {
        icons::type_icon(ext, px)
    }

    fn video_thumbnail(
        &self,
        path: &Path,
        max_side: u32,
    ) -> Result<Option<arke_core::thumbs::Thumbnail>, ShellError> {
        media::video_thumbnail(path, max_side).map_err(ShellError::from)
    }

    fn media_details(
        &self,
        path: &Path,
    ) -> Result<Option<arke_core::media_info::MediaDetails>, ShellError> {
        media::media_details(path).map_err(ShellError::from)
    }

    fn open_video(&self, path: &Path, max: (u32, u32)) -> Option<crate::video_host::VideoSession> {
        Some(crate::video_host::open(path, 0, max))
    }

    fn render_pdf(&self, path: &Path, page: u32, max: (u32, u32)) -> Result<PdfRender, ShellError> {
        pdf::render_pdf(path, page, max).map_err(ShellError::from)
    }

    fn pdf_thumbnail(
        &self,
        path: &Path,
        max_side: u32,
    ) -> Result<Option<arke_core::thumbs::Thumbnail>, ShellError> {
        pdf::pdf_thumbnail(path, max_side).map_err(ShellError::from)
    }

    fn shell_menu(
        &self,
        paths: &[PathBuf],
        background: bool,
        _extended: bool,
    ) -> Result<ShellMenu, ShellError> {
        open::shell_menu(paths, background).map_err(ShellError::from)
    }

    fn invoke_shell_menu(
        &self,
        session: u64,
        id: u32,
        _client_point: (i32, i32),
        _owner: Option<WindowRef>,
    ) -> Result<(), ShellError> {
        open::invoke_shell_menu(session, id).map_err(ShellError::from)
    }

    fn release_shell_menu(&self, session: u64) {
        open::release_shell_menu(session);
    }

    fn reveal_in_explorer(&self, path: &Path, select: bool) -> Result<(), ShellError> {
        open::reveal_in_file_manager(path, select).map_err(ShellError::from)
    }

    fn open_terminal(&self, dir: &Path) -> Result<(), ShellError> {
        open::open_terminal(dir).map_err(ShellError::from)
    }

    fn run_in(&self, command_line: &str, dir: &Path) -> Result<(), ShellError> {
        open::run_in(command_line, dir).map_err(ShellError::from)
    }

    fn run_program(&self, program: &Path, args: &OsStr) -> Result<(), ShellError> {
        open::run_program(program, args).map_err(ShellError::from)
    }

    fn run_with_files(&self, program: &Path, files: &[PathBuf]) -> Result<(), ShellError> {
        open::run_with_files(program, files).map_err(ShellError::from)
    }

    fn create_shortcuts(
        &self,
        sources: &[PathBuf],
        dest: &Path,
    ) -> Result<Vec<PathBuf>, ShellError> {
        open::create_symlinks(sources, dest).map_err(ShellError::from)
    }

    fn shortcut_target(&self, path: &Path) -> Option<(PathBuf, bool)> {
        open::shortcut_target(path)
    }

    fn recent_files(&self, limit: usize) -> Vec<crate::home::RecentFile> {
        recent::recent_files(limit)
            .into_iter()
            .map(|(path, used)| crate::home::RecentFile { path, used })
            .collect()
    }

    fn set_autostart(&self, on: bool) -> Result<(), ShellError> {
        desktop::set_autostart(on).map_err(ShellError::from)
    }

    fn set_start_menu(&self, on: bool) -> Result<(), ShellError> {
        desktop::set_start_menu(on).map_err(ShellError::from)
    }

    fn pick_file(
        &self,
        request: &PickRequest,
        _owner: Option<WindowRef>,
    ) -> Result<Option<PathBuf>, ShellError> {
        picker::pick_file(request).map_err(ShellError::from)
    }

    fn decode_ansi(&self, bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }
}
