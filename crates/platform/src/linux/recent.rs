//! FreeDesktop recently-used files (`~/.local/share/recently-used.xbel`).

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use url::Url;

/// One recently-used file entry `(path, last_used)`.
#[must_use]
pub fn recent_files(limit: usize) -> Vec<(PathBuf, SystemTime)> {
    let Some(local) = crate::paths::local_root() else {
        return Vec::new();
    };
    let xbel = local.join("recently-used.xbel");
    let Ok(text) = fs::read_to_string(xbel) else {
        return Vec::new();
    };
    let Ok(doc) = roxmltree::Document::parse(&text) else {
        return Vec::new();
    };

    let mut items = Vec::new();
    for node in doc.descendants().filter(|n| n.has_tag_name("bookmark")) {
        let Some(href) = node.attribute("href") else {
            continue;
        };
        let Ok(url) = Url::parse(href) else {
            continue;
        };
        if url.scheme() != "file" {
            continue;
        }
        let Ok(path) = url.to_file_path() else {
            continue;
        };
        // Skip directories and non-existent local files (fast metadata check).
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            continue;
        }
        let ts = node
            .attribute("visited")
            .or_else(|| node.attribute("modified"))
            .or_else(|| node.attribute("added"))
            .and_then(parse_iso8601)
            .or_else(|| meta.modified().ok())
            .unwrap_or(UNIX_EPOCH);
        items.push((path, ts));
    }

    items.sort_by(|a, b| b.1.cmp(&a.1));
    items.truncate(limit);
    items
}

pub(crate) fn parse_iso8601(s: &str) -> Option<SystemTime> {
    let trimmed = s.trim();
    let (date, time) = trimmed.split_once('T')?;
    let mut dp = date.split('-');
    let year: i64 = dp.next()?.parse().ok()?;
    let month: i64 = dp.next()?.parse().ok()?;
    let day: i64 = dp.next()?.parse().ok()?;
    let mut tp = time.split(':');
    let hour: i64 = tp.next()?.parse().ok()?;
    let minute: i64 = tp.next()?.parse().ok()?;
    let sec_str = tp.next()?.split(['.', 'Z', '+', '-']).next()?;
    let second: i64 = sec_str.parse().ok()?;
    // Civil date to Unix days (Howard Hinnant's algorithm, UTC).
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second;
    let secs = u64::try_from(secs).ok()?;
    Some(UNIX_EPOCH + Duration::from_secs(secs))
}
