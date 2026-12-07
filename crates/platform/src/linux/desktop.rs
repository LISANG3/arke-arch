//! FreeDesktop `.desktop` entry parsing, MIME type resolution (`mimeapps.list`, `globs2`),
//! launching applications with `%f`/`%F`/`%u`/`%U` expansion, and autostart / application menu
//! registration.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use parking_lot::RwLock;
use url::Url;

use crate::error::PlatformError;

/// A parsed `[Desktop Entry]` of type `Application`.
#[derive(Clone, Debug)]
pub struct DesktopApp {
    /// Desktop ID (e.g. `org.gnome.Evince.desktop`).
    pub id: String,
    /// Display name (localized if available).
    pub name: String,
    /// Raw `Exec=` line.
    pub exec: String,
    /// `Icon=` name or absolute path.
    pub icon: Option<String>,
    /// MIME types declared in `MimeType=`.
    pub mime_types: Vec<String>,
    /// Whether `Terminal=true`.
    pub terminal: bool,
    /// Whether `NoDisplay=true` or `Hidden=true`.
    pub hidden: bool,
}

static APP_CACHE: RwLock<Option<Arc<HashMap<String, DesktopApp>>>> = RwLock::new(None);
static EXT_MIME: OnceLock<HashMap<String, String>> = OnceLock::new();

/// Releases cached `.desktop` application entries (reloaded lazily on next lookup).
pub fn clear_cache() {
    *APP_CACHE.write() = None;
}

/// Standard XDG application directories (user overrides system).
#[must_use]
pub fn application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(local) = crate::paths::local_root() {
        dirs.push(local.join("applications"));
    }
    if let Ok(xdg_data_dirs) = std::env::var("XDG_DATA_DIRS") {
        for part in xdg_data_dirs.split(':').filter(|s| !s.is_empty()) {
            let p = PathBuf::from(part).join("applications");
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    } else {
        dirs.push(PathBuf::from("/usr/local/share/applications"));
        dirs.push(PathBuf::from("/usr/share/applications"));
    }
    dirs
}

/// Loads (or returns cached) map of `desktop_id -> DesktopApp`.
pub fn all_apps() -> Arc<HashMap<String, DesktopApp>> {
    if let Some(cached) = APP_CACHE.read().as_ref() {
        return Arc::clone(cached);
    }
    let locale = crate::linux::ui_locale();
    let mut map = HashMap::new();
    // Iterate lowest priority first so higher priority directories override.
    for dir in application_dirs().into_iter().rev() {
        scan_desktop_dir(&dir, "", &locale, &mut map);
    }
    map.shrink_to_fit();
    let arc = Arc::new(map);
    *APP_CACHE.write() = Some(Arc::clone(&arc));
    arc
}

fn scan_desktop_dir(
    dir: &Path,
    prefix: &str,
    locale: &str,
    out: &mut HashMap<String, DesktopApp>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let sub = entry.file_name().to_string_lossy().into_owned();
            let next_prefix = if prefix.is_empty() {
                format!("{sub}-")
            } else {
                format!("{prefix}{sub}-")
            };
            scan_desktop_dir(&path, &next_prefix, locale, out);
        } else if path.extension().is_some_and(|e| e == "desktop") {
            let fname = entry.file_name().to_string_lossy().into_owned();
            let id = format!("{prefix}{fname}");
            if let Some(app) = parse_desktop_file(&path, &id, locale) {
                out.insert(id, app);
            }
        }
    }
}

fn parse_desktop_file(path: &Path, id: &str, locale: &str) -> Option<DesktopApp> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut entry_type = None;
    let mut name = None;
    let mut localized_name = None;
    let mut exec = None;
    let mut icon = None;
    let mut mime_types = Vec::new();
    let mut terminal = false;
    let mut hidden = false;

    let lang_short = locale.split(['-', '_', '.']).next().unwrap_or("");
    let locale_under = locale.replace('-', "_");

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            in_entry = trimmed == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "Type" => entry_type = Some(v.to_owned()),
            "Name" => name = Some(v.to_owned()),
            "Exec" => exec = Some(v.to_owned()),
            "Icon" => icon = Some(v.to_owned()),
            "Terminal" => terminal = v.eq_ignore_ascii_case("true"),
            "NoDisplay" | "Hidden" => {
                if v.eq_ignore_ascii_case("true") {
                    hidden = true;
                }
            }
            "MimeType" => {
                mime_types.extend(
                    v.split(';')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
            }
            _ if k.starts_with("Name[") && k.ends_with(']') => {
                let tag = &k[5..k.len() - 1];
                if tag.eq_ignore_ascii_case(&locale_under)
                    || tag.eq_ignore_ascii_case(locale)
                    || (localized_name.is_none() && tag.eq_ignore_ascii_case(lang_short))
                {
                    localized_name = Some(v.to_owned());
                }
            }
            _ => {}
        }
    }

    if entry_type.as_deref() != Some("Application") {
        return None;
    }
    Some(DesktopApp {
        id: id.to_owned(),
        name: localized_name.or(name)?,
        exec: exec?,
        icon,
        mime_types,
        terminal,
        hidden,
    })
}

/// Parses `/usr/share/mime/globs2` into `lowercase_ext -> mime_type` once.
fn glob_mime_map() -> &'static HashMap<String, String> {
    EXT_MIME.get_or_init(|| {
        let mut map: HashMap<String, (u32, String)> = HashMap::new();
        for dir in [
            "/usr/share/mime/globs2",
            "/usr/local/share/mime/globs2",
        ] {
            let Ok(text) = fs::read_to_string(dir) else {
                continue;
            };
            for line in text.lines() {
                if line.starts_with('#') || line.is_empty() {
                    continue;
                }
                let mut parts = line.split(':');
                let Ok(weight) = parts.next().unwrap_or_default().parse::<u32>() else {
                    continue;
                };
                let Some(mime) = parts.next() else {
                    continue;
                };
                let Some(pattern) = parts.next() else {
                    continue;
                };
                if let Some(ext) = pattern.strip_prefix("*.")
                    && !ext.contains(['*', '?', '[', '.'])
                {
                    let key = ext.to_ascii_lowercase();
                    let replace = map.get(&key).is_none_or(|(w, _)| weight > *w);
                    if replace {
                        map.insert(key, (weight, mime.to_owned()));
                    }
                }
            }
        }
        map.into_iter().map(|(k, (_, v))| (k, v)).collect()
    })
}

/// Guesses the MIME type for extension `ext` (with or without a leading `.`).
#[must_use]
pub fn mime_for_extension(ext: &str) -> Option<String> {
    let key = ext.trim_start_matches('.').to_ascii_lowercase();
    glob_mime_map().get(&key).cloned()
}

/// Determines the MIME type of `path` (fast extension check first, `xdg-mime` fallback).
#[must_use]
pub fn mime_for_path(path: &Path) -> Option<String> {
    if path.is_dir() {
        return Some("inode/directory".to_owned());
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str())
        && let Some(m) = mime_for_extension(ext)
    {
        return Some(m);
    }
    let out = Command::new("xdg-mime")
        .args(["query", "filetype"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

/// Returns the default `.desktop` ID configured for `mime` via `mimeapps.list` or `xdg-mime`.
#[must_use]
pub fn default_desktop_id(mime: &str) -> Option<String> {
    for list_path in mimeapps_paths() {
        if let Some(id) = lookup_mimeapps_default(&list_path, mime) {
            return Some(id);
        }
    }
    let out = Command::new("xdg-mime")
        .args(["query", "default", mime])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!id.is_empty()).then_some(id)
}

fn mimeapps_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(cfg) = crate::paths::roaming_root() {
        paths.push(cfg.join("mimeapps.list"));
    }
    if let Some(local) = crate::paths::local_root() {
        paths.push(local.join("applications").join("mimeapps.list"));
    }
    paths.push(PathBuf::from("/usr/share/applications/mimeapps.list"));
    paths
}

fn lookup_mimeapps_default(path: &Path, mime: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_default = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_default = trimmed == "[Default Applications]";
            continue;
        }
        if !in_default {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim() == mime
        {
            return v
                .split(';')
                .map(str::trim)
                .find(|s| !s.is_empty())
                .map(str::to_owned);
        }
    }
    None
}

/// Friendly display name of the default application for `path`.
#[must_use]
pub fn default_app_name(path: &Path) -> Option<String> {
    let mime = mime_for_path(path)?;
    let id = default_desktop_id(&mime)?;
    let apps = all_apps();
    apps.get(&id).map(|a| a.name.clone())
}

/// Candidate `.desktop` apps that handle `mime`, with the default app first.
#[must_use]
pub fn apps_for_mime(mime: &str) -> Vec<DesktopApp> {
    let apps = all_apps();
    let default_id = default_desktop_id(mime);
    let mut seen = HashSet::new();
    let mut result = Vec::new();

    if let Some(id) = &default_id
        && let Some(app) = apps.get(id)
        && seen.insert(app.id.clone())
    {
        result.push(app.clone());
    }

    let mut others: Vec<DesktopApp> = apps
        .values()
        .filter(|a| !a.hidden && a.mime_types.iter().any(|m| m == mime))
        .filter(|a| seen.insert(a.id.clone()))
        .cloned()
        .collect();
    others.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    result.extend(others);
    result
}

/// Launches `app` with `files`, expanding FreeDesktop `%f`/`%F`/`%u`/`%U` field codes.
pub fn launch_app(app: &DesktopApp, files: &[PathBuf]) -> Result<(), PlatformError> {
    let tokens = split_exec(&app.exec);
    let Some((prog, raw_args)) = tokens.split_first() else {
        return Err(PlatformError::Host("empty Exec in desktop entry".to_owned()));
    };

    let mut args = Vec::new();
    let mut consumed_files = false;
    for tok in raw_args {
        match tok.as_str() {
            "%f" => {
                if let Some(first) = files.first() {
                    args.push(first.to_string_lossy().into_owned());
                }
                consumed_files = true;
            }
            "%F" => {
                for f in files {
                    args.push(f.to_string_lossy().into_owned());
                }
                consumed_files = true;
            }
            "%u" => {
                if let Some(first) = files.first() {
                    args.push(file_to_uri_or_path(first));
                }
                consumed_files = true;
            }
            "%U" => {
                for f in files {
                    args.push(file_to_uri_or_path(f));
                }
                consumed_files = true;
            }
            "%i" | "%c" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            other => args.push(other.to_owned()),
        }
    }
    if !consumed_files {
        for f in files {
            args.push(f.to_string_lossy().into_owned());
        }
    }

    if app.terminal {
        let mut full = vec![prog.clone()];
        full.extend(args);
        crate::linux::open::open_terminal_with_cmd(None, &full)?;
        return Ok(());
    }

    let mut cmd = Command::new(prog);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()?;
    Ok(())
}

fn file_to_uri_or_path(path: &Path) -> String {
    Url::from_file_path(path)
        .map_or_else(|()| path.to_string_lossy().into_owned(), |u| u.to_string())
}

/// Splits a `.desktop` `Exec=` string honoring quotes and backslash escapes.
pub(crate) fn split_exec(exec: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), ch) if ch == q => quote = None,
            (Some(_), '\\') => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            (Some(_), ch) => cur.push(ch),
            (None, '"' | '\'') => quote = Some(c),
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            (None, ch) if ch.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            (None, ch) => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Path to Arke's application menu entry (`~/.local/share/applications/arke.desktop`).
#[must_use]
pub fn app_desktop_path() -> Option<PathBuf> {
    crate::paths::local_root().map(|r| r.join("applications").join("arke.desktop"))
}

/// Path to Arke's autostart entry (`~/.config/autostart/arke.desktop`).
#[must_use]
pub fn autostart_desktop_path() -> Option<PathBuf> {
    crate::paths::roaming_root().map(|r| r.join("autostart").join("arke.desktop"))
}

/// Writes or removes `~/.local/share/applications/arke.desktop`.
pub fn set_start_menu(on: bool) -> Result<(), PlatformError> {
    let Some(path) = app_desktop_path() else {
        return Ok(());
    };
    write_or_remove_desktop(&path, on, "%U", false)
}

/// Writes or removes `~/.config/autostart/arke.desktop`.
pub fn set_autostart(on: bool) -> Result<(), PlatformError> {
    let Some(path) = autostart_desktop_path() else {
        return Ok(());
    };
    write_or_remove_desktop(&path, on, "--background", true)
}

fn write_or_remove_desktop(
    path: &Path,
    on: bool,
    args: &str,
    autostart: bool,
) -> Result<(), PlatformError> {
    if !on {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(PlatformError::Io(e)),
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let exe = std::env::current_exe()?;
    let exe_str = exe.to_string_lossy();
    let exec_line = if args.is_empty() {
        format!("\"{exe_str}\"")
    } else {
        format!("\"{exe_str}\" {args}")
    };
    let mut content = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Arke\n\
         GenericName=File Manager\n\
         Comment=Fast GPU-rendered file manager\n\
         Exec={exec_line}\n\
         Icon=arke\n\
         Terminal=false\n\
         Categories=System;FileTools;FileManager;Utility;\n\
         StartupWMClass=arke\n"
    );
    if !autostart {
        content.push_str("MimeType=inode/directory;\n");
    }
    fs::write(path, content)?;
    Ok(())
}
