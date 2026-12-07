//! Native Linux file open dialog via XDG Desktop Portal (`ashpd`), falling back to `zenity`.

use std::path::PathBuf;
use std::process::Command;

use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};

use crate::error::PlatformError;
use crate::types::PickRequest;

/// Opens a single-file selection dialog and returns the chosen path, or `None` if cancelled.
pub fn pick_file(request: &PickRequest) -> Result<Option<PathBuf>, PlatformError> {
    match pick_via_portal(request) {
        Ok(res) => Ok(res),
        Err(err) => {
            log::debug!("XDG FileChooser portal failed ({err}), falling back to zenity");
            pick_via_zenity(request)
        }
    }
}

fn pick_via_portal(request: &PickRequest) -> Result<Option<PathBuf>, ashpd::Error> {
    futures_lite::future::block_on(async {
        let mut req = SelectedFiles::open_file()
            .title(request.title.as_str())
            .multiple(false);

        let patterns: Vec<&str> = request
            .patterns
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if !patterns.is_empty() {
            let mut filter = FileFilter::new(&request.filter_name);
            for pat in patterns {
                filter = filter.glob(pat);
            }
            req = req.filter(filter);
        }
        if let Some(folder) = &request.folder
            && folder.is_dir()
        {
            req = req.current_folder(folder)?;
        }

        let response = match req.send().await?.response() {
            Ok(selected) => selected,
            Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let path = response
            .uris()
            .first()
            .and_then(|u| url::Url::parse(u.as_str()).ok())
            .and_then(|u| u.to_file_path().ok());
        Ok(path)
    })
}

fn pick_via_zenity(request: &PickRequest) -> Result<Option<PathBuf>, PlatformError> {
    let mut cmd = Command::new("zenity");
    cmd.arg("--file-selection")
        .arg("--title")
        .arg(&request.title);
    if !request.patterns.is_empty() {
        let globs = request
            .patterns
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !globs.is_empty() {
            cmd.arg(format!("--file-filter={} | {globs}", request.filter_name));
        }
    }
    if let Some(folder) = &request.folder {
        let mut s = folder.to_string_lossy().into_owned();
        if !s.ends_with('/') {
            s.push('/');
        }
        cmd.arg("--filename").arg(s);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    Ok((!path.is_empty()).then(|| PathBuf::from(path)))
}
