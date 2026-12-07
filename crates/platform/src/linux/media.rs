//! Video thumbnails and audio/video metadata on Linux via isolated `ffmpeg` / `ffprobe`
//! subprocesses.

use std::path::Path;
use std::process::{Command, Stdio};

use arke_core::media_info::MediaDetails;
use arke_core::thumbs::Thumbnail;

use crate::error::PlatformError;

/// Extracts one frame from video `path` fitted within `max_side` px via `ffmpeg`.
pub fn video_thumbnail(path: &Path, max_side: u32) -> Result<Option<Thumbnail>, PlatformError> {
    let max_side = max_side.clamp(32, 1024);
    let filter = format!(
        "scale='if(gt(iw,ih),min({max_side},iw),-2)':'if(gt(iw,ih),-2,min({max_side},ih))'"
    );
    // Try seeking to 1.5s first (skips black intro frames), fallback to frame 0 for short clips.
    for seek in ["1.5", "0"] {
        let out = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-ss",
                seek,
                "-i",
            ])
            .arg(path)
            .args([
                "-frames:v",
                "1",
                "-vf",
                &filter,
                "-f",
                "image2pipe",
                "-vcodec",
                "png",
                "-",
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Ok(out) = out else {
            return Ok(None);
        };
        if out.status.success() && !out.stdout.is_empty() {
            let Ok(img) = image::load_from_memory_with_format(&out.stdout, image::ImageFormat::Png)
            else {
                continue;
            };
            let rgba = img.to_rgba8();
            return Ok(Some(Thumbnail {
                width: rgba.width(),
                height: rgba.height(),
                rgba: rgba.into_raw(),
            }));
        }
    }
    Ok(None)
}

/// Reads video/audio resolution, duration and bitrate using `ffprobe`.
pub fn media_details(path: &Path) -> Result<Option<MediaDetails>, PlatformError> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else {
        return Ok(None);
    };
    if !out.status.success() || out.stdout.is_empty() {
        return Ok(None);
    }
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return Ok(None);
    };

    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut stream_bitrate: Option<u32> = None;

    if let Some(streams) = json.get("streams").and_then(serde_json::Value::as_array) {
        for s in streams {
            let codec_type = s
                .get("codec_type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if codec_type == "video" && width.is_none() {
                let w = s
                    .get("width")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0);
                let h = s
                    .get("height")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0);
                if let (Some(w), Some(h)) = (w, h) {
                    width = Some(w);
                    height = Some(h);
                }
            }
            if stream_bitrate.is_none()
                && let Some(br) = s
                    .get("bit_rate")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|v| v.parse::<u32>().ok())
                    .filter(|&v| v > 0)
            {
                stream_bitrate = Some(br);
            }
        }
    }

    let format = json.get("format");
    let duration_ms = format
        .and_then(|f| f.get("duration"))
        .and_then(serde_json::Value::as_str)
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0)
        .map(|secs| (secs * 1000.0) as u64);

    let bitrate = format
        .and_then(|f| f.get("bit_rate"))
        .and_then(serde_json::Value::as_str)
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&v| v > 0)
        .or(stream_bitrate);

    let details = MediaDetails {
        width,
        height,
        duration_ms,
        bitrate,
    };
    Ok((!details.is_empty()).then_some(details))
}
