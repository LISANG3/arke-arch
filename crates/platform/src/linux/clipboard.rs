//! Linux file & text clipboard (Wayland via `wl-clipboard-rs` multi-MIME, with X11 `xclip`
//! fallback). Interoperates with Dolphin, Nautilus, Thunar, browsers and terminals using
//! `x-special/gnome-copied-files`, `text/uri-list` and `text/plain;charset=utf-8`.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use url::Url;
use wl_clipboard_rs::copy::{MimeSource, MimeType as CopyMime, Options as CopyOptions, Source};
use wl_clipboard_rs::paste::{ClipboardType, Error as PasteError, MimeType as PasteMime, Seat, get_contents};

use crate::error::PlatformError;
use crate::types::ClipboardFiles;

/// Monotonic sequence counter bumped whenever Arke writes the clipboard or sees a change.
static CLIP_SEQ: AtomicU32 = AtomicU32::new(1);
/// Cached "clipboard probably has files" flag, refreshed on writes and background probes.
static HAS_FILES: AtomicBool = AtomicBool::new(false);
/// Background probe currently running.
static PROBING: AtomicBool = AtomicBool::new(false);
/// Last background probe timestamp (unix ms), to debounce repeated UI render queries.
static LAST_PROBE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Max image file size to also attach as a raw image MIME type when copying a single image.
const MAX_CLIPBOARD_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

fn encode_uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for p in paths {
        if let Ok(u) = Url::from_file_path(p) {
            out.push_str(u.as_str());
            out.push_str("\r\n");
        }
    }
    out
}

fn image_mime_for_path(path: &std::path::Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("png") {
        Some("image/png")
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        Some("image/jpeg")
    } else if ext.eq_ignore_ascii_case("webp") {
        Some("image/webp")
    } else if ext.eq_ignore_ascii_case("gif") {
        Some("image/gif")
    } else if ext.eq_ignore_ascii_case("bmp") {
        Some("image/bmp")
    } else {
        None
    }
}

fn encode_gnome_copied(files: &ClipboardFiles) -> String {
    let verb = if files.cut { "cut" } else { "copy" };
    let uris = files
        .paths
        .iter()
        .filter_map(|p| Url::from_file_path(p).ok())
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    format!("{verb}\n{uris}")
}

fn encode_plain_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_gnome_copied(text: &str) -> Option<ClipboardFiles> {
    let mut lines = text.lines();
    let head = lines.next()?.trim();
    let cut = match head {
        "cut" => true,
        "copy" => false,
        _ => return None,
    };
    let paths: Vec<PathBuf> = lines
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter_map(|u| Url::parse(u).ok()?.to_file_path().ok())
        .collect();
    (!paths.is_empty()).then_some(ClipboardFiles { paths, cut })
}

fn parse_uri_list(text: &str) -> Option<ClipboardFiles> {
    let paths: Vec<PathBuf> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|u| Url::parse(u).ok()?.to_file_path().ok())
        .collect();
    (!paths.is_empty()).then_some(ClipboardFiles { paths, cut: false })
}

/// Puts `files` on the clipboard (Wayland multi-MIME or X11 `xclip`) and returns the new sequence.
pub fn set_clipboard_files(files: &ClipboardFiles) -> Result<u32, PlatformError> {
    if files.paths.is_empty() {
        return Err(PlatformError::ClipboardEmpty);
    }
    let gnome = encode_gnome_copied(files);
    let uri_list = encode_uri_list(&files.paths);
    let plain = encode_plain_paths(&files.paths);

    if is_wayland() {
        let mut opts = CopyOptions::new();
        opts.serve_requests(wl_clipboard_rs::copy::ServeRequests::Unlimited);
        let mut sources = vec![
            MimeSource {
                source: Source::Bytes(gnome.into_bytes().into_boxed_slice()),
                mime_type: CopyMime::Specific("x-special/gnome-copied-files".to_owned()),
            },
            MimeSource {
                source: Source::Bytes(uri_list.into_bytes().into_boxed_slice()),
                mime_type: CopyMime::Specific("text/uri-list".to_owned()),
            },
        ];
        if files.cut {
            sources.push(MimeSource {
                source: Source::Bytes(b"1".to_vec().into_boxed_slice()),
                mime_type: CopyMime::Specific("application/x-kde-cutselection".to_owned()),
            });
        } else if let [single] = files.paths.as_slice()
            && let Some(mime) = image_mime_for_path(single)
            && std::fs::metadata(single)
                .is_ok_and(|m| m.is_file() && m.len() <= MAX_CLIPBOARD_IMAGE_BYTES)
            && let Ok(bytes) = std::fs::read(single)
        {
            sources.push(MimeSource {
                source: Source::Bytes(bytes.into_boxed_slice()),
                mime_type: CopyMime::Specific(mime.to_owned()),
            });
        }
        sources.push(MimeSource {
            source: Source::Bytes(plain.into_bytes().into_boxed_slice()),
            mime_type: CopyMime::Text,
        });
        if let Err(err) = opts.copy_multi(sources) {
            log::warn!("wl-clipboard-rs copy_multi failed ({err}), falling back to wl-copy");
            wl_copy_fallback("text/uri-list", &encode_uri_list(&files.paths))?;
        }
    } else {
        xclip_set("x-special/gnome-copied-files", &gnome)?;
    }

    HAS_FILES.store(true, Ordering::Relaxed);
    let seq = CLIP_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    Ok(seq)
}

/// Puts plain UTF-8 text on the clipboard.
pub fn set_clipboard_text(text: &str) -> Result<(), PlatformError> {
    if is_wayland() {
        let opts = CopyOptions::new();
        if let Err(err) = opts.copy(
            Source::Bytes(text.as_bytes().to_vec().into_boxed_slice()),
            CopyMime::Text,
        ) {
            log::warn!("wl-clipboard-rs text copy failed ({err}), falling back to wl-copy");
            wl_copy_fallback("text/plain;charset=utf-8", text)?;
        }
    } else {
        xclip_set("UTF8_STRING", text)?;
    }
    HAS_FILES.store(false, Ordering::Relaxed);
    CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Reads files from the clipboard (preferring `x-special/gnome-copied-files`, then `text/uri-list`).
pub fn clipboard_files() -> Result<Option<(ClipboardFiles, u32)>, PlatformError> {
    let found = if is_wayland() {
        read_wayland_mime("x-special/gnome-copied-files")
            .and_then(|s| parse_gnome_copied(&s))
            .or_else(|| read_wayland_mime("text/uri-list").and_then(|s| parse_uri_list(&s)))
    } else {
        xclip_get("x-special/gnome-copied-files")
            .and_then(|s| parse_gnome_copied(&s))
            .or_else(|| xclip_get("text/uri-list").and_then(|s| parse_uri_list(&s)))
    };
    HAS_FILES.store(found.is_some(), Ordering::Relaxed);
    let seq = CLIP_SEQ.load(Ordering::Relaxed);
    Ok(found.map(|f| (f, seq)))
}

/// Clears the clipboard only if its sequence number is still `seq`.
pub fn clear_clipboard_if(seq: u32) {
    if CLIP_SEQ.load(Ordering::Relaxed) != seq {
        return;
    }
    if is_wayland() {
        let _ = wl_clipboard_rs::copy::clear(
            wl_clipboard_rs::copy::ClipboardType::Regular,
            wl_clipboard_rs::copy::Seat::All,
        );
    } else {
        let _ = xclip_set("UTF8_STRING", "");
    }
    HAS_FILES.store(false, Ordering::Relaxed);
    CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
}

/// Current clipboard sequence number (non-blocking, UI-thread safe).
#[must_use]
pub fn clipboard_seq() -> u32 {
    CLIP_SEQ.load(Ordering::Relaxed)
}

/// Whether the clipboard holds files (UI-thread safe; triggers a debounced background MIME probe
/// so files copied in other Linux apps enable Paste without blocking rendering).
#[must_use]
pub fn clipboard_has_files() -> bool {
    maybe_probe_async();
    HAS_FILES.load(Ordering::Relaxed)
}

fn maybe_probe_async() {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let prev = LAST_PROBE_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(prev) < 400 {
        return;
    }
    if PROBING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    LAST_PROBE_MS.store(now_ms, Ordering::Relaxed);
    crate::spawn_thread("arke-clip-probe", || {
        let has = probe_has_files_sync();
        let was = HAS_FILES.swap(has, Ordering::Relaxed);
        if was != has {
            CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
        }
        PROBING.store(false, Ordering::Relaxed);
    });
}

fn probe_has_files_sync() -> bool {
    if is_wayland() {
        if let Ok(mimes) = wl_clipboard_rs::paste::get_mime_types(ClipboardType::Regular, Seat::Unspecified) {
            return mimes.contains("x-special/gnome-copied-files")
                || mimes.contains("text/uri-list");
        }
        return false;
    }
    Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "TARGETS", "-o"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| {
            let text = String::from_utf8_lossy(&o.stdout);
            text.contains("x-special/gnome-copied-files") || text.contains("text/uri-list")
        })
}

fn read_wayland_mime(mime: &str) -> Option<String> {
    match get_contents(ClipboardType::Regular, Seat::Unspecified, PasteMime::Specific(mime)) {
        Ok((mut pipe, _)) => {
            let mut buf = Vec::new();
            pipe.read_to_end(&mut buf).ok()?;
            String::from_utf8(buf).ok()
        }
        Err(PasteError::NoSeats | PasteError::ClipboardEmpty | PasteError::NoMimeType) => None,
        Err(_) => {
            // Fallback to `wl-paste` if direct data-control failed.
            let out = Command::new("wl-paste")
                .args(["--no-newline", "--type", mime])
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        }
    }
}

fn wl_copy_fallback(mime: &str, data: &str) -> Result<(), PlatformError> {
    let mut child = Command::new("wl-copy")
        .args(["--type", mime])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        std::io::Write::write_all(&mut stdin, data.as_bytes())?;
    }
    let _ = child.wait();
    Ok(())
}

fn xclip_set(target: &str, data: &str) -> Result<(), PlatformError> {
    let mut child = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", target])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        std::io::Write::write_all(&mut stdin, data.as_bytes())?;
    }
    let _ = child.wait();
    Ok(())
}

fn xclip_get(target: &str) -> Option<String> {
    let out = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", target, "-o"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}
