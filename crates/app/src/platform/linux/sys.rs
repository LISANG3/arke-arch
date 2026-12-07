//! Linux implementation of [`crate::platform::sys`].

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::Arc;

use arke_core::journal::{Cursor, Journal, JournalCallback};
use arke_core::net::{NetProbe, Reach};
use arke_platform::linux;
use arke_remote::RemoteResult;
use arke_remote::mtp::{Device, Object, Portable};

use super::VirtualDrop;
use crate::platform::DropEffect;
use crate::shell::{ShellError, WindowRef};

pub(crate) use super::pipe::{
    Listener, ask, listen, process_exe, quit_resident_of, resident_exists, send, serve,
};
pub(crate) use arke_platform::linux::drives::{
    drive_seeks, fixed_drive_roots, is_network_path, network_drive_roots, watch_drives,
};
pub(crate) use arke_platform::linux::icons::registered_type_name;
pub(crate) use arke_platform::linux::portal::{
    background_work_ok, connection_metered, system_accent,
};
pub(crate) use arke_platform::linux::process::{
    file_in_use, lower_io_priority, memory_use, process_running, run_elevated,
    set_background_priority, set_thread_background_priority, trim_memory, wait_for_process,
};
pub(crate) use arke_platform::linux::release_caches as release_platform_caches;
pub(crate) use arke_platform::linux::time::clock;
pub(crate) use arke_platform::linux::{
    double_click_time, mouse_hover_time, os_str_to_wide, os_string_from_wide, raw_command_line,
    shutting_down, system_display_locale, text_locale, ui_locale, user_locale_name,
};
pub(crate) use arke_remote::creds::SecretService as SystemSecrets;

// ─── User, search service & portable devices

pub(crate) const fn current_user_sid() -> Option<String> {
    None
}

/// Search service journal: Linux uses Arke's built-in multi-threaded directory scanner + disk
/// cache without a privileged NTFS MFT daemon.
#[derive(Default)]
pub(crate) struct SearchServiceJournal;

impl SearchServiceJournal {
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl Journal for SearchServiceJournal {
    fn cursor(&self, _root: &Path) -> Option<Cursor> {
        None
    }

    fn follow(
        &self,
        _root: &Path,
        _from: Cursor,
        _on_event: JournalCallback,
    ) -> io::Result<Box<dyn Send>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

pub(crate) const fn search_service_installed() -> bool {
    false
}

pub(crate) const fn search_service_version() -> Option<String> {
    None
}

pub(crate) const fn search_service_profiles() -> Option<arke_core::dirsize::Profiles> {
    None
}

#[derive(Default)]
pub(crate) struct SystemPortable(linux::mtp::LinuxPortable);

impl SystemPortable {
    pub(crate) fn new() -> Self {
        Self(linux::mtp::LinuxPortable::default())
    }
}

impl Portable for SystemPortable {
    fn devices(&self) -> RemoteResult<Vec<Device>> {
        self.0.devices()
    }

    fn list(&self, device: &str, path: &str) -> RemoteResult<Vec<Object>> {
        self.0.list(device, path)
    }

    fn stat(&self, device: &str, path: &str) -> RemoteResult<Object> {
        self.0.stat(device, path)
    }

    fn read(
        &self,
        device: &str,
        path: &str,
        out: &mut dyn io::Write,
        max: u64,
        sink: &dyn arke_remote::TransferSink,
    ) -> RemoteResult<u64> {
        self.0.read(device, path, out, max, sink)
    }
}

// ─── System UI preferences

pub(crate) const fn keyboard_cues_always() -> bool {
    false
}

pub(crate) const fn pointer_is_touch_or_pen() -> bool {
    false
}

pub(crate) fn refresh_ui_settings() {
    linux::portal::refresh_portal_settings();
    crate::motion::set_system_setting(linux::portal::animations_enabled());
}

pub(crate) fn sync_ui_settings(cx: &mut gpui::App) {
    refresh_ui_settings();
    cx.set_reduce_motion(!crate::motion::enabled());
}

pub(crate) const fn set_dark_frame(_window: WindowRef, _dark: bool) {}

pub(crate) const fn supports_mica() -> bool {
    false
}

// ─── Windows (managed by Wayland compositor / WM)

pub(crate) fn windows_front_to_back() -> Vec<isize> {
    Vec::new()
}

pub(crate) const fn bring_to_front(_window: WindowRef, _also: Option<u32>) {}

pub(crate) const fn move_window(
    _window: WindowRef,
    _monitor: u64,
    _screen: gpui::Bounds<gpui::Pixels>,
    _bounds: gpui::Bounds<gpui::Pixels>,
) {
}

pub(crate) const fn restore_window(_window: WindowRef) {}

pub(crate) fn serve_window_requests(
    _handler: impl Fn(isize, &[u8]) -> Option<Vec<u8>> + Send + Sync + 'static,
) {
}

pub(crate) const fn label_app_window(_window: WindowRef) {}

pub(crate) const fn take_taskbar_identity() {}

// ─── Process, system & network

pub(crate) fn open_in_explorer(target: &str) -> bool {
    Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

pub(crate) const fn windows_version() -> Option<(u32, u32, u32)> {
    None
}

pub(crate) const fn dos_device(_letter: char) -> Option<String> {
    None
}

pub(crate) struct SystemNetProbe;

impl NetProbe for SystemNetProbe {
    fn unc(&self, _path: &Path) -> Option<PathBuf> {
        None
    }

    fn reach(&self, _server: &str) -> Reach {
        Reach::Unknown
    }
}

/// WebDAV HTTP transport backed by `ureq` with system CA roots and proxy support.
pub(crate) fn webdav_transport() -> Option<Arc<dyn arke_remote::dav::Transport>> {
    let ua = format!("Arke/{}", crate::build_info::VERSION);
    Some(Arc::new(linux::http::LinuxDavTransport::new(&ua)))
}

pub(crate) const fn cloud_files_available() -> bool {
    false
}

// ─── File ops & drags

pub(crate) const fn set_fast_copy(_on: bool) {}

pub(crate) const fn set_fast_recycle(_on: bool) {}

pub(crate) const fn is_virtual_drop(_paths: &[PathBuf]) -> bool {
    false
}

pub(crate) const fn is_shell_drop(_paths: &[PathBuf]) -> bool {
    false
}

pub(crate) const fn drop_for_shell(
    _dest: &Path,
    _modifiers: gpui::Modifiers,
) -> Option<Result<(), ShellError>> {
    None
}

pub(crate) const fn take_virtual_drop() -> Option<Result<VirtualDrop, ShellError>> {
    None
}

pub(crate) struct ThreadSetup;

pub(crate) const fn clipboard_thread() -> ThreadSetup {
    ThreadSetup
}

pub(crate) const fn drop_thread() -> ThreadSetup {
    ThreadSetup
}

pub(crate) const fn drop_allows(_effect: DropEffect) -> bool {
    true
}

pub(crate) const fn show_drop_effect(_effect: Option<DropEffect>) {}

pub(crate) const fn dropped_with_right_button() -> bool {
    false
}

pub(crate) fn run_on_file_op_thread<T: Send>(f: impl FnOnce() -> T + Send) -> io::Result<T> {
    Ok(f())
}

// ─── Lifecycle

pub(crate) const fn before_quit() {}

pub(crate) const fn warm_up_recycle_bin() {}

pub(crate) fn run_helper(args: &[String]) -> Option<ExitCode> {
    match args.get(1).map(String::as_str) {
        Some(linux::elevate::HELPER_ARG) => Some(linux::elevate::run_helper()),
        Some(linux::portal_chooser::DAEMON_ARG) => Some(linux::portal_chooser::run_portal_daemon()),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ElevationPlan {
    Normal,
}

pub(crate) const fn elevation_plan() -> ElevationPlan {
    ElevationPlan::Normal
}

pub(crate) const fn start_unelevated(_plan: ElevationPlan) -> bool {
    false
}

pub(crate) const RELAUNCHED_ARG: &str = "--relaunched";

pub(crate) const fn remembered_redirection_policy(stored: bool) -> bool {
    stored
}

pub(crate) fn restart_unguarded(_by_policy: impl FnOnce() -> bool) -> bool {
    false
}

pub(crate) const fn attach_parent_console() -> bool {
    false
}

pub(crate) const fn end_with_arke(_child: &Child) {}

pub(crate) fn on_crash(_handler: fn(u32, usize, &str)) {}

pub(crate) const fn without_any_console(command: &mut Command) -> &mut Command {
    command
}

pub(crate) const fn without_console(command: &mut Command) -> &mut Command {
    command
}

// ─── Video host (Quick Look playback via ffmpeg + PulseAudio/PipeWire + POSIX shm ring)

pub(crate) use arke_platform::linux::video::{
    OpenRequest as VideoOpenRequest, Opened as VideoOpened, Player as VideoPlayer,
    PlayerEvent as VideoEvent, close_shared_handle, precise_timer as precise_video_timer,
};

pub(crate) fn update_jump_list(_pinned: &[PathBuf], _recent: &[PathBuf]) -> Result<(), ShellError> {
    Ok(())
}

pub(crate) const fn registered_default_icon(_ext: &str) -> Option<String> {
    None
}
