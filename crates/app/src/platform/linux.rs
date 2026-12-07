//! Linux glue combining `arke_platform::linux` with app state (settings, i18n, IPC, GPUI).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::platform::error::PlatformError;
use crate::platform::types::OpProgress;

pub(crate) mod pipe;
pub(crate) mod shell;
pub(crate) mod sys;

pub(crate) use shell::LinuxShell;

/// Virtual drops are a Windows OLE concept; Linux drag-and-drop uses filesystem paths / URIs.
pub(crate) enum VirtualDrop {}

pub(crate) struct Extraction {
    pub(crate) top: Vec<PathBuf>,
    pub(crate) cancelled: bool,
    pub(crate) failed: Option<PlatformError>,
}

impl VirtualDrop {
    pub(crate) fn subject(&self) -> Option<(String, usize)> {
        match *self {}
    }

    pub(crate) fn extract(self, _stage: &Path, _progress: &OpProgress) -> Extraction {
        match self {}
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SharedTexture {
    pub(crate) id: u64,
    pub(crate) handles: Arc<[u64]>,
    pub(crate) current: Arc<AtomicUsize>,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl SharedTexture {
    pub(crate) fn current_index(&self) -> usize {
        self.current.load(Ordering::Acquire)
    }
}

impl PartialEq for SharedTexture {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && Arc::ptr_eq(&self.current, &other.current)
            && self.handles == other.handles
            && (self.width, self.height) == (other.width, other.height)
    }
}

impl Eq for SharedTexture {}

/// Linux default file manager takeover (`xdg-mime` + D-Bus `org.freedesktop.FileManager1`).
pub(crate) mod takeover {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};

    use gpui::{App, Entity};

    use crate::settings::SettingsStore;

    pub(crate) use arke_platform::linux::takeover::FileManagerWatcher as Watcher;
    pub(crate) use arke_platform::linux::takeover::describe_registration;

    pub(crate) enum KeyHook {}

    impl KeyHook {
        pub(crate) fn start(_tx: flume::Sender<()>) -> Option<Self> {
            None
        }
    }

    pub(crate) const fn key_skips_handler() -> bool {
        false
    }

    pub(crate) const fn forward_until_idle() {}

    pub(crate) const fn is_server_start_arg(_arg: &str) -> bool {
        false
    }

    pub(crate) fn serve() -> flume::Receiver<bool> {
        let (tx, rx) = flume::bounded(1);
        let _ = tx.send(true);
        rx
    }

    pub(crate) enum ShowInFolder {}

    impl ShowInFolder {
        pub(crate) fn wait(self) {
            match self {}
        }
    }

    pub(crate) fn catch_show_in_folder(
        _folder: PathBuf,
        _deliver: impl FnOnce(PathBuf, Vec<PathBuf>) + Send + 'static,
    ) -> Option<ShowInFolder> {
        None
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct AdminProgramsStatus {
        pub(crate) missing: bool,
        pub(crate) busy: bool,
    }

    impl AdminProgramsStatus {
        pub(crate) const fn shows_line(self, setting_on: bool) -> bool {
            setting_on && self.missing
        }
    }

    pub(crate) fn admin_programs_status(_cx: &App) -> AdminProgramsStatus {
        AdminProgramsStatus::default()
    }

    pub(crate) const fn fix_admin_programs(_cx: &mut App) {}

    /// Keeps `xdg-mime default arke.desktop inode/directory` synchronized with Settings.
    pub(crate) fn follow_registration(
        store: &Entity<SettingsStore>,
        resident: bool,
        cx: &mut App,
    ) {
        if !resident || crate::paths::is_portable() {
            return;
        }
        static LAST: AtomicBool = AtomicBool::new(false);
        let apply = |on: bool| {
            if LAST.swap(on, Ordering::AcqRel) != on {
                arke_platform::spawn_thread("arke-xdg-mime", move || {
                    let _ = arke_platform::linux::takeover::set_default_file_manager(on);
                });
            }
        };
        let initial = store.read(cx).settings.open_folders_in_arke;
        if initial {
            apply(true);
        }
        cx.observe(store, move |store, cx| {
            apply(store.read(cx).settings.open_folders_in_arke);
        })
        .detach();
    }

    /// `arke --restore-explorer`: restores previous default `inode/directory` file manager.
    pub(crate) fn restore_cli() -> bool {
        arke_platform::linux::takeover::set_default_file_manager(false)
    }

    pub(crate) fn registration_allowed() -> bool {
        !crate::paths::is_portable()
    }
}

/// Linux StatusNotifierItem system tray.
pub(crate) mod tray {
    use rust_i18n::t;

    use crate::platform::tray::TrayCommand;
    pub(crate) use arke_platform::linux::tray::{remove, set_takeover, set_update, set_visible};

    pub(crate) fn install() -> Option<flume::Receiver<TrayCommand>> {
        arke_platform::linux::tray::install(labels)
    }

    fn labels(update: Option<&str>) -> arke_platform::linux::tray::Labels {
        arke_platform::linux::tray::Labels {
            open: t!("tray.open").into_owned(),
            takeover: t!("tray.takeover").into_owned(),
            quit: t!("tray.quit").into_owned(),
            update: update.map(|version| t!("tray.update", version = version).into_owned()),
        }
    }
}

/// Linux HTTPS GETs via `ureq`.
pub(crate) mod http {
    pub(crate) use arke_platform::linux::http::{get_resumed_via, get_text, get_text_via};
}
