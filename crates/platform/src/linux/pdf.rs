//! PDF page rendering and thumbnails on Linux via isolated `pdfinfo` / `pdftoppm` subprocesses.

use std::path::Path;
use std::process::{Command, Stdio};

use arke_core::thumbs::Thumbnail;

use crate::error::PlatformError;
use crate::types::PdfRender;

/// Queries the total page count of `path` using `pdfinfo`.
fn page_count(path: &Path) -> Option<u32> {
    let out = Command::new("pdfinfo")
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pages:") {
            return rest.trim().parse::<u32>().ok();
        }
    }
    None
}

/// Renders 0-based `page` of PDF `path` fitted within `max` pixels using `pdftoppm`.
pub fn render_pdf(path: &Path, page: u32, max: (u32, u32)) -> Result<PdfRender, PlatformError> {
    let pages = page_count(path).unwrap_or(1).max(1);
    let page_1 = page.saturating_add(1).min(pages);
    let scale_to = max.0.max(max.1).clamp(64, 4096);

    let out = Command::new("pdftoppm")
        .args([
            "-png",
            "-singlefile",
            "-f",
            &page_1.to_string(),
            "-l",
            &page_1.to_string(),
            "-scale-to",
            &scale_to.to_string(),
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;

    if !out.status.success() || out.stdout.is_empty() {
        return Err(PlatformError::Host("pdftoppm failed to render PDF page".to_owned()));
    }

    let img = image::load_from_memory_with_format(&out.stdout, image::ImageFormat::Png)
        .map_err(|e| PlatformError::Host(format!("invalid PNG from pdftoppm: {e}")))?;
    let fitted = if img.width() > max.0 || img.height() > max.1 {
        img.thumbnail(max.0.max(1), max.1.max(1))
    } else {
        img
    };
    let rgba = fitted.to_rgba8();
    Ok(PdfRender {
        pages,
        image: Thumbnail {
            width: rgba.width(),
            height: rgba.height(),
            rgba: rgba.into_raw(),
        },
    })
}

/// Renders page 0 of PDF `path` fitted within `max_side` px as a list thumbnail.
pub fn pdf_thumbnail(path: &Path, max_side: u32) -> Result<Option<Thumbnail>, PlatformError> {
    match render_pdf(path, 0, (max_side, max_side)) {
        Ok(r) => Ok(Some(r.image)),
        Err(_) => Ok(None),
    }
}
