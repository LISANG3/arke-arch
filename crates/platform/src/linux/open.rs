//! Opening files, terminals, commands, shortcuts/symlinks, "Reveal in file manager", and the
//! Linux "Open with" context menu session store.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use url::Url;

use crate::error::PlatformError;
use crate::linux::desktop::{self, DesktopApp};
use crate::linux::icons;
use crate::types::{ShellMenu, ShellMenuEntry};

static MENU_SESSION_ID: AtomicU64 = AtomicU64::new(1);

struct LinuxMenuSession {
    paths: Vec<PathBuf>,
    actions: HashMap<u32, MenuAction>,
}

enum MenuAction {
    LaunchApp(DesktopApp),
    OpenTerminal(PathBuf),
}

static MENU_SESSIONS: Mutex<Option<HashMap<u64, LinuxMenuSession>>> = Mutex::new(None);

/// Opens `path` with its default application (or runs executable scripts/binaries).
pub fn open(path: &Path) -> Result<(), PlatformError> {
    if is_executable_file(path) && !path.is_dir() {
        let mut cmd = Command::new(path);
        if let Some(parent) = path.parent() {
            cmd.current_dir(parent);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()?;
        return Ok(());
    }
    if let Some(mime) = desktop::mime_for_path(path)
        && let Some(id) = desktop::default_desktop_id(&mime)
        && let Some(app) = desktop::all_apps().get(&id)
    {
        return desktop::launch_app(app, &[path.to_path_buf()]);
    }
    Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

/// Opens multiple files, grouping those sharing the same default `.desktop` handler into one call.
pub fn open_many(paths: &[PathBuf]) -> Vec<(PathBuf, PlatformError)> {
    let mut errors = Vec::new();
    let apps = desktop::all_apps();
    let mut groups: Vec<(Option<String>, Vec<PathBuf>)> = Vec::new();

    for path in paths {
        let id = if is_executable_file(path) && !path.is_dir() {
            None
        } else {
            desktop::mime_for_path(path).and_then(|m| desktop::default_desktop_id(&m))
        };
        if let Some(id) = id {
            if let Some((_, list)) = groups.iter_mut().find(|(k, _)| k.as_deref() == Some(&id)) {
                list.push(path.clone());
            } else {
                groups.push((Some(id), vec![path.clone()]));
            }
        } else {
            groups.push((None, vec![path.clone()]));
        }
    }

    for (id, files) in groups {
        if let Some(id) = id
            && let Some(app) = apps.get(&id)
        {
            if let Err(err) = desktop::launch_app(app, &files) {
                for f in files {
                    errors.push((f, PlatformError::Host(err.to_string())));
                }
            }
            continue;
        }
        for f in files {
            if let Err(err) = open(&f) {
                errors.push((f, err));
            }
        }
    }
    errors
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if meta.permissions().mode() & 0o111 == 0 {
        return false;
    }
    // Check ELF magic or `#!` shebang so plain files on FAT/NTFS with +x aren't executed as apps.
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 4];
    let Ok(n) = std::io::Read::read(&mut f, &mut head) else {
        return false;
    };
    (n >= 4 && head == [0x7f, b'E', b'L', b'F']) || (n >= 2 && head[0] == b'#' && head[1] == b'!')
}

/// Detects and opens a terminal emulator in `dir`.
pub fn open_terminal(dir: &Path) -> Result<(), PlatformError> {
    open_terminal_with_cmd(Some(dir), &[])
}

/// Opens a terminal emulator, optionally in `dir` and executing `cmd_args`.
pub fn open_terminal_with_cmd(
    dir: Option<&Path>,
    cmd_args: &[String],
) -> Result<(), PlatformError> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(term) = std::env::var("TERMINAL")
        && !term.trim().is_empty()
    {
        candidates.push(term.trim().to_owned());
    }
    for term in [
        "xdg-terminal-exec",
        "kitty",
        "alacritty",
        "foot",
        "ghostty",
        "wezterm",
        "konsole",
        "gnome-terminal",
        "xfce4-terminal",
        "xterm",
    ] {
        if !candidates.iter().any(|c| c == term) {
            candidates.push(term.to_owned());
        }
    }

    for bin in candidates {
        if which_in_path(&bin).is_none() {
            continue;
        }
        let mut command = Command::new(&bin);
        if let Some(d) = dir {
            command.current_dir(d);
            match bin.as_str() {
                "kitty" => {
                    command.arg("--directory").arg(d);
                }
                "alacritty" | "konsole" => {
                    command.arg("--working-directory").arg(d);
                }
                "foot" => {
                    command.arg("--working-directory").arg(d);
                }
                "wezterm" => {
                    command.args(["start", "--cwd"]).arg(d);
                }
                _ => {}
            }
        }
        if !cmd_args.is_empty() {
            match bin.as_str() {
                "kitty" | "foot" | "wezterm" => {
                    command.arg("--").args(cmd_args);
                }
                "gnome-terminal" => {
                    command.arg("--").args(cmd_args);
                }
                _ => {
                    command.arg("-e").args(cmd_args);
                }
            }
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if command.spawn().is_ok() {
            return Ok(());
        }
    }
    Err(PlatformError::Host(
        "no terminal emulator found (set $TERMINAL)".to_owned(),
    ))
}

fn which_in_path(bin: &str) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.is_absolute() && p.is_file() {
        return Some(p.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Runs a shell command line typed into the path bar inside `dir`.
pub fn run_in(command_line: &str, dir: &Path) -> Result<(), PlatformError> {
    let trimmed = command_line.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let mut cmd = Command::new("sh");
    cmd.args(["-c", trimmed])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()?;
    Ok(())
}

/// Runs `program` with raw arguments string.
pub fn run_program(program: &Path, args: &OsStr) -> Result<(), PlatformError> {
    let arg_str = args.to_string_lossy();
    let parts = split_shell_args(&arg_str);
    let mut cmd = Command::new(program);
    cmd.args(&parts)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()?;
    Ok(())
}

/// Runs `program` passing `files` as positional arguments.
pub fn run_with_files(program: &Path, files: &[PathBuf]) -> Result<(), PlatformError> {
    let mut cmd = Command::new(program);
    cmd.args(files)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()?;
    Ok(())
}

fn split_shell_args(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), ch) if ch == q => quote = None,
            (Some(_), '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            (Some(_), ch) => cur.push(ch),
            (None, '"' | '\'') => quote = Some(c),
            (None, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            (None, ch) if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            (None, ch) => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Reveals `path` in the system file manager via D-Bus `org.freedesktop.FileManager1`, falling
/// back to `xdg-open` on its parent folder.
pub fn reveal_in_file_manager(path: &Path, select: bool) -> Result<(), PlatformError> {
    if select
        && let Ok(uri) = Url::from_file_path(path)
        && reveal_via_dbus(uri.as_str()).is_ok()
    {
        return Ok(());
    }
    let dir = if select {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    Command::new("xdg-open")
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn reveal_via_dbus(uri: &str) -> zbus::Result<()> {
    futures_lite::future::block_on(async {
        let conn = crate::linux::dbus::session().await?;
        let proxy = zbus::Proxy::new(
            &conn,
            "org.freedesktop.FileManager1",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1",
        )
        .await?;
        proxy.call_noreply("ShowItems", &(vec![uri], "")).await
    })
}

/// Creates symbolic links in `dest` pointing to each item in `sources`.
pub fn create_symlinks(sources: &[PathBuf], dest: &Path) -> Result<Vec<PathBuf>, PlatformError> {
    let mut created = Vec::with_capacity(sources.len());
    for src in sources {
        let name = src
            .file_name()
            .map_or_else(|| "link".to_owned(), |n| n.to_string_lossy().into_owned());
        let mut target = dest.join(&name);
        let mut n = 2u32;
        while fs::symlink_metadata(&target).is_ok() {
            target = dest.join(format!("{name} ({n})"));
            n += 1;
        }
        symlink(src, &target)?;
        created.push(target);
    }
    Ok(created)
}

/// Resolves a `.desktop` link target (URL or Path) or symlink target.
#[must_use]
pub fn shortcut_target(path: &Path) -> Option<(PathBuf, bool)> {
    if fs::symlink_metadata(path).ok()?.file_type().is_symlink() {
        let target = arke_core::link::link_target(path).ok()?;
        let is_dir = fs::metadata(&target).is_ok_and(|m| m.is_dir());
        return Some((target, is_dir));
    }
    if path.extension().is_some_and(|e| e == "desktop") {
        let text = fs::read_to_string(path).ok()?;
        for line in text.lines() {
            if let Some(url) = line.trim().strip_prefix("URL=")
                && let Ok(parsed) = Url::parse(url.trim())
                && let Ok(fp) = parsed.to_file_path()
            {
                let is_dir = fs::metadata(&fp).is_ok_and(|m| m.is_dir());
                return Some((fp, is_dir));
            }
        }
    }
    None
}

/// Builds a Linux "More options" menu listing matching `.desktop` applications ("Open with")
/// and folder actions.
pub fn shell_menu(paths: &[PathBuf], background: bool) -> Result<ShellMenu, PlatformError> {
    let session_id = MENU_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let mut entries = Vec::new();
    let mut actions = HashMap::new();
    let mut next_id = 1u32;

    if background {
        if let Some(dir) = paths.first() {
            actions.insert(next_id, MenuAction::OpenTerminal(dir.clone()));
            entries.push(ShellMenuEntry::Item {
                id: next_id,
                verb: Some("terminal".to_owned()),
                label: "Open in Terminal".to_owned(),
                access: None,
                enabled: true,
                checked: false,
                default: false,
                icon: None,
            });
            next_id += 1;
        }
    } else if let Some(first) = paths.first() {
        if let Some(mime) = desktop::mime_for_path(first) {
            let apps = desktop::apps_for_mime(&mime);
            let mut open_with_children = Vec::new();
            for (idx, app) in apps.into_iter().take(12).enumerate() {
                let icon = app
                    .icon
                    .as_deref()
                    .and_then(|name| icons::load_icon_by_name(name, 20));
                let id = next_id;
                next_id += 1;
                let label = app.name.clone();
                actions.insert(id, MenuAction::LaunchApp(app));
                open_with_children.push(ShellMenuEntry::Item {
                    id,
                    verb: (idx == 0).then(|| "open".to_owned()),
                    label,
                    access: None,
                    enabled: true,
                    checked: false,
                    default: idx == 0,
                    icon,
                });
            }
            if !open_with_children.is_empty() {
                entries.push(ShellMenuEntry::Submenu {
                    label: "Open with".to_owned(),
                    access: None,
                    enabled: true,
                    icon: None,
                    children: open_with_children,
                    lazy: None,
                });
            }
        }
    }
    let _ = next_id;

    let mut guard = MENU_SESSIONS.lock();
    let map = guard.get_or_insert_with(HashMap::new);
    map.insert(
        session_id,
        LinuxMenuSession {
            paths: paths.to_vec(),
            actions,
        },
    );

    Ok(ShellMenu {
        session: session_id,
        entries,
        partial: false,
        filling: Vec::new(),
    })
}

/// Invokes a command from a Linux [`shell_menu`] session and releases the session.
pub fn invoke_shell_menu(session_id: u64, id: u32) -> Result<(), PlatformError> {
    let session = {
        let mut guard = MENU_SESSIONS.lock();
        guard.as_mut().and_then(|m| m.remove(&session_id))
    }
    .ok_or(PlatformError::MenuExpired)?;
    let action = session.actions.get(&id).ok_or(PlatformError::MenuExpired)?;
    match action {
        MenuAction::LaunchApp(app) => desktop::launch_app(app, &session.paths),
        MenuAction::OpenTerminal(dir) => open_terminal(dir),
    }
}

/// Releases a [`shell_menu`] session without invoking any entry.
pub fn release_shell_menu(session_id: u64) {
    let mut guard = MENU_SESSIONS.lock();
    if let Some(m) = guard.as_mut() {
        m.remove(&session_id);
    }
}
