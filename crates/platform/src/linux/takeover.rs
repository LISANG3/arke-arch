//! Linux default file manager registration (`xdg-mime default arke.desktop inode/directory`)
//! and `org.freedesktop.FileManager1` D-Bus service so "Show in folder" from other Linux apps
//! opens directly in Arke.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use arke_core::takeover::Target;
use url::Url;

use crate::linux::desktop;
use crate::takeover::OpenRequest;

const PREV_HANDLER_FILE: &str = "prev-file-manager";

fn prev_handler_path() -> Option<PathBuf> {
    crate::paths::roaming_file(PREV_HANDLER_FILE)
}

fn dbus_filemanager1_service_path() -> Option<PathBuf> {
    crate::paths::local_root().map(|r| {
        r.join("dbus-1")
            .join("services")
            .join("org.freedesktop.FileManager1.service")
    })
}

/// Writes or removes the user-level D-Bus activation file for `org.freedesktop.FileManager1` so
/// "Show in folder" launches Arke even when it is not yet running.
pub fn set_dbus_filemanager1_service(on: bool) -> bool {
    let Some(path) = dbus_filemanager1_service_path() else {
        return false;
    };
    let ok = if !on {
        match fs::remove_file(&path) {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        }
    } else {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let exe_str = exe.display().to_string();
        let exec_line = if exe_str.contains(char::is_whitespace) {
            format!("\"{exe_str}\" --background")
        } else {
            format!("{exe_str} --background")
        };
        let has_unit = crate::paths::roaming_root().is_some_and(|r| {
            r.join("systemd")
                .join("user")
                .join("arke-filemanager.service")
                .is_file()
        });
        let mut content =
            format!("[D-BUS Service]\nName=org.freedesktop.FileManager1\nExec={exec_line}\n");
        if has_unit {
            content.push_str("SystemdService=arke-filemanager.service\n");
        }
        fs::write(&path, content).is_ok()
    };
    if ok {
        let _ = Command::new("systemctl")
            .args(["--user", "reload", "dbus-broker"])
            .status();
    }
    ok
}

/// Registers (`on = true`) or restores (`on = false`) the default `inode/directory` handler.
pub fn set_default_file_manager(on: bool) -> bool {
    if on {
        let current = desktop::default_desktop_id("inode/directory");
        if let Some(prev) = current
            && prev != "arke.desktop"
            && let Some(save_path) = prev_handler_path()
        {
            if let Some(p) = save_path.parent() {
                let _ = fs::create_dir_all(p);
            }
            let _ = fs::write(save_path, prev);
        }
        if let Err(err) = desktop::set_start_menu(true) {
            log::warn!("could not write arke.desktop: {err}");
            return false;
        }
        let _ = set_dbus_filemanager1_service(true);
        Command::new("xdg-mime")
            .args(["default", "arke.desktop", "inode/directory"])
            .status()
            .is_ok_and(|s| s.success())
    } else {
        let _ = set_dbus_filemanager1_service(false);
        let prev = prev_handler_path()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s != "arke.desktop");
        if let Some(prev) = prev {
            let ok = Command::new("xdg-mime")
                .args(["default", &prev, "inode/directory"])
                .status()
                .is_ok_and(|s| s.success());
            if let Some(p) = prev_handler_path() {
                let _ = fs::remove_file(p);
            }
            return ok;
        }
        true
    }
}

/// Describes the current `inode/directory` handler for bug reports.
#[must_use]
pub fn describe_registration() -> Vec<String> {
    let mut lines = Vec::new();
    let handler = desktop::default_desktop_id("inode/directory").unwrap_or_else(|| "(none)".into());
    lines.push(format!("xdg-mime inode/directory: {handler}"));
    if let Some(p) = desktop::app_desktop_path() {
        lines.push(format!(
            "arke.desktop: {} ({})",
            p.display(),
            if p.is_file() { "present" } else { "missing" }
        ));
    }
    lines
}

/// D-Bus `org.freedesktop.FileManager1` service forwarding `ShowFolders`/`ShowItems` into Arke.
pub struct FileManagerWatcher {
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for FileManagerWatcher {
    fn drop(&mut self) {
        self.active.store(false, std::sync::atomic::Ordering::Release);
        crate::spawn_thread("arke-fm1-stop", || {
            let _ = futures_lite::future::block_on(async {
                let conn = crate::linux::dbus::session().await?;
                let _ = conn
                    .object_server()
                    .remove::<FileManager1, _>("/org/freedesktop/FileManager1")
                    .await;
                let _ = conn.release_name("org.freedesktop.FileManager1").await;
                Ok::<(), zbus::Error>(())
            });
        });
    }
}

struct FileManager1 {
    tx: flume::Sender<OpenRequest>,
}

#[zbus::interface(name = "org.freedesktop.FileManager1")]
impl FileManager1 {
    fn show_folders(&self, uris: Vec<String>, _startup_id: &str) {
        for uri in uris {
            let Some(path) = uri_to_path(&uri) else {
                continue;
            };
            let (reply, _) = flume::bounded(1);
            let _ = self.tx.send(OpenRequest {
                target: Target::Folder(path),
                select: Vec::new(),
                explorer_thread: 0,
                early: false,
                unchecked: false,
                reply,
            });
        }
    }

    fn show_items(&self, uris: Vec<String>, _startup_id: &str) {
        let mut by_parent: Vec<(PathBuf, Vec<String>)> = Vec::new();
        for uri in uris {
            let Some(path) = uri_to_path(&uri) else {
                continue;
            };
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                continue;
            };
            let name = name.to_string_lossy().into_owned();
            if let Some((_, list)) = by_parent.iter_mut().find(|(p, _)| p == parent) {
                list.push(name);
            } else {
                by_parent.push((parent.to_path_buf(), vec![name]));
            }
        }
        for (folder, select) in by_parent {
            let (reply, _) = flume::bounded(1);
            let _ = self.tx.send(OpenRequest {
                target: Target::Folder(folder),
                select,
                explorer_thread: 0,
                early: false,
                unchecked: false,
                reply,
            });
        }
    }

    fn show_item_properties(&self, uris: Vec<String>, startup_id: &str) {
        self.show_items(uris, startup_id);
    }
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    if uri.starts_with('/') {
        return Some(PathBuf::from(uri));
    }
    Url::parse(uri).ok()?.to_file_path().ok()
}

impl FileManagerWatcher {
    /// Registers `org.freedesktop.FileManager1` on the shared session D-Bus connection to handle
    /// "Show in folder". The setup thread exits as soon as registration completes.
    #[must_use]
    pub fn start(tx: flume::Sender<OpenRequest>) -> Option<Self> {
        let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let guard = std::sync::Arc::clone(&active);
        crate::spawn_thread("arke-filemanager1", move || {
            let res: zbus::Result<()> = futures_lite::future::block_on(async move {
                let conn = crate::linux::dbus::session().await?;
                if !guard.load(std::sync::atomic::Ordering::Acquire) {
                    return Ok(());
                }
                conn.object_server()
                    .at("/org/freedesktop/FileManager1", FileManager1 { tx })
                    .await?;
                conn.request_name("org.freedesktop.FileManager1").await?;
                if !guard.load(std::sync::atomic::Ordering::Acquire) {
                    let _ = conn
                        .object_server()
                        .remove::<FileManager1, _>("/org/freedesktop/FileManager1")
                        .await;
                    let _ = conn.release_name("org.freedesktop.FileManager1").await;
                }
                Ok(())
            });
            if let Err(err) = res {
                log::debug!("org.freedesktop.FileManager1 not claimed: {err}");
            }
        });
        Some(Self { active })
    }
}
