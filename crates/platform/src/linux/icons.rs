//! XDG Icon Theme lookup (PNG + SVG rasterization via `resvg`/`tiny-skia`) and MIME type
//! display names from `/usr/share/mime`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use arke_core::thumbs::Thumbnail;
use parking_lot::Mutex;

use crate::linux::desktop;

static ICON_THEME: OnceLock<Vec<String>> = OnceLock::new();
static ICON_PATH_CACHE: Mutex<Option<HashMap<(String, u32), Option<PathBuf>>>> = Mutex::new(None);
static MIME_NAMES: Mutex<Option<HashMap<String, Option<String>>>> = Mutex::new(None);

/// Releases cached icon path and MIME display name lookups (refilled lazily on demand).
pub fn clear_caches() {
    *ICON_PATH_CACHE.lock() = None;
    *MIME_NAMES.lock() = None;
}

/// Resolves the ordered list of icon themes to search (user's active theme + fallbacks).
fn icon_themes() -> &'static [String] {
    ICON_THEME.get_or_init(|| {
        let mut themes = Vec::new();
        if let Some(active) = detect_active_icon_theme() {
            themes.push(active);
        }
        for fallback in [
            "Papirus-Dark",
            "Papirus",
            "Adwaita",
            "breeze-dark",
            "breeze",
            "hicolor",
        ] {
            if !themes.iter().any(|t| t == fallback) {
                themes.push(fallback.to_owned());
            }
        }
        themes
    })
}

fn detect_active_icon_theme() -> Option<String> {
    // 1. GTK 3/4 settings.ini
    if let Some(cfg) = crate::paths::roaming_root() {
        for sub in ["gtk-4.0/settings.ini", "gtk-3.0/settings.ini"] {
            if let Ok(text) = fs::read_to_string(cfg.join(sub)) {
                for line in text.lines() {
                    if let Some(val) = line.trim().strip_prefix("gtk-icon-theme-name")
                        && let Some((_, name)) = val.split_once('=')
                    {
                        let name = name.trim().trim_matches('"');
                        if !name.is_empty() {
                            return Some(name.to_owned());
                        }
                    }
                }
            }
        }
        // 2. KDE kdeglobals
        if let Ok(text) = fs::read_to_string(cfg.join("kdeglobals")) {
            let mut in_icons = false;
            for line in text.lines() {
                let t = line.trim();
                if t.starts_with('[') {
                    in_icons = t == "[Icons]";
                    continue;
                }
                if in_icons
                    && let Some(val) = t.strip_prefix("Theme=")
                    && !val.trim().is_empty()
                {
                    return Some(val.trim().to_owned());
                }
            }
        }
    }
    None
}

fn icon_base_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = crate::paths::home_dir() {
        dirs.push(home.join(".icons"));
    }
    if let Some(local) = crate::paths::local_root() {
        dirs.push(local.join("icons"));
    }
    dirs.push(PathBuf::from("/usr/local/share/icons"));
    dirs.push(PathBuf::from("/usr/share/icons"));
    dirs
}

/// Finds an icon file path for `name` (either an absolute path or an XDG icon theme name).
fn find_icon_file(name: &str, size: u32) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.is_absolute() && p.is_file() {
        return Some(p.to_path_buf());
    }
    let key = (name.to_owned(), size);
    if let Some(cached) = ICON_PATH_CACHE.lock().as_ref().and_then(|m| m.get(&key)) {
        return cached.clone();
    }

    let found = search_icon_file(name, size);
    let mut guard = ICON_PATH_CACHE.lock();
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() > 2048 {
        map.clear();
    }
    map.insert(key, found.clone());
    found
}

fn search_icon_file(name: &str, size: u32) -> Option<PathBuf> {
    let base_dirs = icon_base_dirs();
    let size_bucket = match size {
        0..=16 => &["16x16", "22x22", "24x24", "32x32", "scalable", "48x48"][..],
        17..=24 => &["24x24", "22x22", "32x32", "scalable", "48x48", "16x16"][..],
        25..=36 => &["32x32", "48x48", "scalable", "64x64", "24x24"][..],
        37..=56 => &["48x48", "64x64", "scalable", "32x32", "128x128"][..],
        _ => &["scalable", "128x128", "64x64", "48x48", "256x256"][..],
    };
    let categories = ["mimetypes", "apps", "places", "actions", "status", "devices"];

    for theme in icon_themes() {
        for base in &base_dirs {
            let theme_dir = base.join(theme);
            if !theme_dir.is_dir() {
                continue;
            }
            for bucket in size_bucket {
                for cat in categories {
                    // Check `<theme>/<size>/<cat>/<name>.{svg,png}` and `<theme>/<cat>/<size>/<name>.{svg,png}`.
                    for (a, b) in [(*bucket, cat), (cat, *bucket)] {
                        let dir = theme_dir.join(a).join(b);
                        if !dir.is_dir() {
                            continue;
                        }
                        for ext in ["svg", "png"] {
                            let candidate = dir.join(format!("{name}.{ext}"));
                            if candidate.is_file() {
                                return Some(candidate);
                            }
                        }
                    }
                }
            }
        }
    }
    for ext in ["svg", "png"] {
        let pixmap = Path::new("/usr/share/pixmaps").join(format!("{name}.{ext}"));
        if pixmap.is_file() {
            return Some(pixmap);
        }
    }
    None
}

/// Loads an icon by XDG icon name (or absolute path) into an RGBA `Thumbnail` of `size` px.
#[must_use]
pub fn load_icon_by_name(name: &str, size: u32) -> Option<Thumbnail> {
    let target = size.clamp(16, 256);
    let path = find_icon_file(name, target)?;
    load_icon_path(&path, target)
}

/// Loads an icon file (SVG or PNG/ICO) into an RGBA `Thumbnail` fitted to `target` px.
#[must_use]
pub fn load_icon_path(path: &Path, target: u32) -> Option<Thumbnail> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if ext.as_deref() == Some("svg") {
        return render_svg(path, target);
    }
    let img = image::open(path).ok()?;
    let resized = if img.width() != target || img.height() != target {
        img.resize_exact(target, target, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = resized.to_rgba8();
    Some(Thumbnail {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    })
}

fn render_svg(path: &Path, size: u32) -> Option<Thumbnail> {
    let bytes = fs::read(path).ok()?;
    let opts = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(&bytes, &opts).ok()?;
    let mut pixmap = tiny_skia::Pixmap::new(size, size)?;
    let tree_size = tree.size();
    let sx = size as f32 / tree_size.width().max(1.0);
    let sy = size as f32 / tree_size.height().max(1.0);
    let scale = sx.min(sy);
    let tx = (size as f32 - tree_size.width() * scale) * 0.5;
    let ty = (size as f32 - tree_size.height() * scale) * 0.5;
    let transform = tiny_skia::Transform::from_scale(scale, scale).post_translate(tx, ty);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    // tiny-skia produces premultiplied RGBA; unpremultiply for GPUI / `Thumbnail` straight RGBA.
    let mut rgba = pixmap.take();
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3];
        if a > 0 && a < 255 {
            let af = f32::from(a) / 255.0;
            px[0] = ((f32::from(px[0]) / af).round() as u32).min(255) as u8;
            px[1] = ((f32::from(px[1]) / af).round() as u32).min(255) as u8;
            px[2] = ((f32::from(px[2]) / af).round() as u32).min(255) as u8;
        }
    }
    Some(Thumbnail {
        width: size,
        height: size,
        rgba,
    })
}

/// Icon for a file extension (`ext`, lowercase without dot) via MIME type -> XDG Icon Theme.
#[must_use]
pub fn type_icon(ext: &str, px: u32) -> Option<Thumbnail> {
    let size = if px == 0 { 48 } else { px.clamp(16, 256) };
    let mime = desktop::mime_for_extension(ext)?;
    let icon_name = mime.replace('/', "-");
    if let Some(thumb) = load_icon_by_name(&icon_name, size) {
        return Some(thumb);
    }
    let generic = mime
        .split_once('/')
        .map(|(cat, _)| format!("{cat}-x-generic"))?;
    load_icon_by_name(&generic, size)
}

/// File's own icon (`.desktop` `Icon=`, `.svg`, `.ico`, or fallback via MIME).
#[must_use]
pub fn file_icon(path: &Path, size: u32) -> Option<Thumbnail> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if ext.as_deref() == Some("desktop") {
        let text = fs::read_to_string(path).ok()?;
        for line in text.lines() {
            if let Some(icon) = line.trim().strip_prefix("Icon=") {
                return load_icon_by_name(icon.trim(), size);
            }
        }
        return None;
    }
    if matches!(ext.as_deref(), Some("ico" | "svg")) {
        return load_icon_path(path, size.clamp(16, 256));
    }
    ext.as_deref().and_then(|e| type_icon(e, size))
}

/// Localized display name for a file extension from `/usr/share/mime/<type>.xml`.
#[must_use]
pub fn registered_type_name(ext: &str) -> Option<String> {
    let key = ext.trim_start_matches('.').to_ascii_lowercase();
    if let Some(cached) = MIME_NAMES.lock().as_ref().and_then(|m| m.get(&key)) {
        return cached.clone();
    }
    let found = lookup_mime_comment(&key);
    let mut guard = MIME_NAMES.lock();
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() > 2048 {
        map.clear();
    }
    map.insert(key, found.clone());
    drop(guard);
    found
}

fn lookup_mime_comment(ext: &str) -> Option<String> {
    let mime = desktop::mime_for_extension(ext)?;
    let xml_path = Path::new("/usr/share/mime").join(format!("{mime}.xml"));
    let text = fs::read_to_string(xml_path).ok()?;
    let doc = roxmltree::Document::parse(&text).ok()?;
    let locale = crate::linux::ui_locale();
    let lang_short = locale.split(['-', '_', '.']).next().unwrap_or("");
    let locale_under = locale.replace('-', "_");
    let script_alias = if locale.eq_ignore_ascii_case("zh-CN") {
        Some("zh-Hans-CN")
    } else if locale.eq_ignore_ascii_case("zh-TW") || locale.eq_ignore_ascii_case("zh-HK") {
        Some("zh-Hant-TW")
    } else {
        None
    };
    let mut default_comment = None;
    let mut short_match = None;
    for node in doc.descendants().filter(|n| n.has_tag_name("comment")) {
        let xml_lang = node
            .attribute(("http://www.w3.org/XML/1998/namespace", "lang"))
            .or_else(|| node.attribute("lang"));
        let Some(body) = node.text().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        match xml_lang {
            None => default_comment = Some(body.to_owned()),
            Some(l)
                if l.eq_ignore_ascii_case(&locale_under)
                    || l.eq_ignore_ascii_case(&locale)
                    || script_alias.is_some_and(|a| l.eq_ignore_ascii_case(a)) =>
            {
                return Some(body.to_owned());
            }
            Some(l) if l.eq_ignore_ascii_case(lang_short) => {
                short_match = Some(body.to_owned());
            }
            _ => {}
        }
    }
    short_match.or(default_comment)
}
