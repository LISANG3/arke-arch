//! `org.freedesktop.impl.portal.FileChooser` D-Bus portal backend (`arke --portal-daemon`).
//!
//! Serves `OpenFile`, `SaveFile`, and `SaveFiles` at `/org/freedesktop/portal/desktop` under the
//! bus name `org.freedesktop.impl.portal.desktop.arke`, delegating each interactive dialog to a
//! short-lived `arke --file-chooser` GPUI window and exporting `org.freedesktop.impl.portal.Request`
//! so the calling application can cancel an active dialog via `Request.Close()`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use serde::{Deserialize, Serialize};
use url::Url;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::linux::desktop;

/// CLI flag invoking the long-lived FileChooser D-Bus portal backend daemon.
pub const DAEMON_ARG: &str = "--portal-daemon";
/// CLI flag invoking the interactive GPUI FileChooser window.
pub const CHOOSER_ARG: &str = "--file-chooser";
/// Well-known session D-Bus name for Arke's portal backend.
pub const PORTAL_BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.arke";

/// Which kind of file dialog the calling application requested.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ChooserMode {
    /// Open one or more files, or one or more folders when `directory == true`.
    Open {
        /// Allow selecting multiple items.
        multiple: bool,
        /// Pick folders instead of files.
        directory: bool,
    },
    /// Pick a single destination file path to save into.
    Save {
        /// Suggested file name (without parent folder).
        current_name: Option<String>,
    },
    /// Pick a destination folder into which `files` will be saved.
    SaveFiles {
        /// File names to save into the chosen directory.
        files: Vec<String>,
    },
}

/// One pattern inside a portal file filter (`(u32, String)` in D-Bus `a(us)`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterPattern {
    /// `0` = shell glob (`*.png`), `1` = MIME type (`image/*`, `application/pdf`).
    pub kind: u32,
    /// Raw pattern string.
    pub pattern: String,
}

/// One user-selectable file filter (`(sa(us))` in D-Bus).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChooserFilter {
    /// Display name (e.g. `"Images"`).
    pub name: String,
    /// Patterns matched by this filter.
    pub patterns: Vec<FilterPattern>,
}

impl ChooserFilter {
    /// Whether `path` (a regular file) matches any pattern in this filter.
    #[must_use]
    pub fn matches(&self, path: &Path) -> bool {
        if self.patterns.is_empty() {
            return true;
        }
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        let file_mime = desktop::mime_for_path(path).unwrap_or_default();
        for pat in &self.patterns {
            if pat.kind == 0 {
                if glob_match_ci(&pat.pattern, &file_name) {
                    return true;
                }
            } else if pat.kind == 1 && mime_matches(&pat.pattern, &file_mime) {
                return true;
            }
        }
        false
    }
}

/// Case-insensitive glob matching supporting `*`, `?`, and `[abc]` character classes.
#[must_use]
pub fn glob_match_ci(pattern: &str, text: &str) -> bool {
    if pattern == "*" || pattern == "*.*" {
        return true;
    }
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '?' {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == '[' {
            if let Some(close) = p[pi + 1..].iter().position(|&c| c == ']') {
                let class = &p[pi + 1..pi + 1 + close];
                let negated = class.first() == Some(&'!') || class.first() == Some(&'^');
                let chars = if negated { &class[1..] } else { class };
                let hit = chars.contains(&t[ti]);
                if hit != negated {
                    pi += close + 2;
                    ti += 1;
                    continue;
                }
            }
            if let Some(sp) = star_pi {
                pi = sp + 1;
                star_ti += 1;
                ti = star_ti;
            } else {
                return false;
            }
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn mime_matches(pattern: &str, actual: &str) -> bool {
    if pattern == "*/*" || pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix("/*") {
        actual
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
    } else {
        pattern.eq_ignore_ascii_case(actual)
    }
}

/// Request handed from `arke --portal-daemon` to `arke --file-chooser` over stdin JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChooserRequest {
    /// Window title.
    pub title: String,
    /// Calling application ID (e.g. `org.mozilla.firefox`).
    pub app_id: String,
    /// Accept button label (mnemonic underscores already stripped).
    pub accept_label: Option<String>,
    /// Dialog mode (`open`, `save`, `save_files`).
    pub mode: ChooserMode,
    /// Starting folder (if valid on disk).
    pub current_folder: Option<PathBuf>,
    /// Optional filters to display.
    pub filters: Vec<ChooserFilter>,
    /// Default selected filter index inside `filters`, if requested.
    pub current_filter_index: Option<usize>,
}

/// Reply sent from `arke --file-chooser` back to `arke --portal-daemon` over stdout JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChooserResponse {
    /// User accepted with the selected paths.
    Accepted {
        /// Selected absolute filesystem paths.
        paths: Vec<PathBuf>,
        /// Index of the active filter inside `ChooserRequest::filters`, if any.
        filter_index: Option<usize>,
    },
    /// User cancelled or closed the dialog.
    Cancelled,
}

fn strip_mnemonic(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_' {
            if chars.peek() == Some(&'_') {
                out.push('_');
                let _ = chars.next();
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn bytes_to_path(raw: &[u8]) -> Option<PathBuf> {
    let trimmed = raw
        .iter()
        .position(|&b| b == 0)
        .map_or(raw, |nul| &raw[..nul]);
    if trimmed.is_empty() {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(
        trimmed.to_vec(),
    )))
}

fn opt_bool(options: &HashMap<String, OwnedValue>, key: &str) -> bool {
    options
        .get(key)
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

fn opt_string(options: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|v| String::try_from(v.clone()).ok())
        .filter(|s| !s.is_empty())
}

fn opt_path_bytes(options: &HashMap<String, OwnedValue>, key: &str) -> Option<PathBuf> {
    let val = options.get(key)?;
    let bytes: Vec<u8> = val.clone().try_into().ok()?;
    bytes_to_path(&bytes)
}

type RawFilter = (String, Vec<(u32, String)>);

fn decode_filter(raw: RawFilter) -> ChooserFilter {
    ChooserFilter {
        name: raw.0,
        patterns: raw
            .1
            .into_iter()
            .map(|(kind, pattern)| FilterPattern { kind, pattern })
            .collect(),
    }
}

fn encode_filter_value(filter: &ChooserFilter) -> Option<OwnedValue> {
    let pats: Vec<(u32, String)> = filter
        .patterns
        .iter()
        .map(|p| (p.kind, p.pattern.clone()))
        .collect();
    let tuple: (String, Vec<(u32, String)>) = (filter.name.clone(), pats);
    OwnedValue::try_from(Value::from(tuple)).ok()
}

fn parse_filters(options: &HashMap<String, OwnedValue>) -> (Vec<ChooserFilter>, Option<usize>) {
    let mut filters: Vec<ChooserFilter> = options
        .get("filters")
        .and_then(|v| Vec::<RawFilter>::try_from(v.clone()).ok())
        .unwrap_or_default()
        .into_iter()
        .map(decode_filter)
        .collect();

    let current = options
        .get("current_filter")
        .and_then(|v| RawFilter::try_from(v.clone()).ok())
        .map(decode_filter);

    let mut current_index = None;
    if let Some(cur) = current {
        if let Some(ix) = filters.iter().position(|f| f == &cur) {
            current_index = Some(ix);
        } else {
            filters.insert(0, cur);
            current_index = Some(0);
        }
    } else if !filters.is_empty() {
        current_index = Some(0);
    }
    (filters, current_index)
}

/// Exported at `handle` while a FileChooser request is live so the caller can abort it.
struct PortalRequest {
    child_pid: Arc<AtomicI32>,
    aborted: Arc<AtomicBool>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl PortalRequest {
    #[zbus(name = "Close")]
    fn close(&self) {
        self.aborted.store(true, Ordering::Release);
        let pid = self.child_pid.load(Ordering::Acquire);
        if pid > 0 {
            // SAFETY: sending `SIGTERM` to the child `arke --file-chooser` we spawned.
            let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
}

struct FileChooserPortal {
    conn: zbus::Connection,
}

impl FileChooserPortal {
    async fn run_dialog(
        &self,
        handle: OwnedObjectPath,
        request: ChooserRequest,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let child_pid = Arc::new(AtomicI32::new(0));
        let aborted = Arc::new(AtomicBool::new(false));
        let req_obj = PortalRequest {
            child_pid: Arc::clone(&child_pid),
            aborted: Arc::clone(&aborted),
        };
        let registered = self.conn.object_server().at(&handle, req_obj).await.is_ok();

        let (tx, rx) = flume::bounded::<Option<ChooserResponse>>(1);
        let req_clone = request.clone();
        let pid_slot = Arc::clone(&child_pid);
        let aborted_check = Arc::clone(&aborted);
        std::thread::spawn(move || {
            let reply = spawn_chooser_ui(&req_clone, &pid_slot, &aborted_check);
            let _ = tx.send(reply);
        });

        let reply = rx.recv_async().await.ok().flatten();
        if registered {
            let _ = self
                .conn
                .object_server()
                .remove::<PortalRequest, _>(&handle)
                .await;
        }

        if aborted.load(Ordering::Acquire) {
            return (2, HashMap::new());
        }

        let Some(ChooserResponse::Accepted {
            paths,
            filter_index,
        }) = reply
        else {
            return (1, HashMap::new());
        };

        let uris: Vec<String> = paths
            .into_iter()
            .filter_map(|p| Url::from_file_path(&p).ok().map(String::from))
            .collect();
        if uris.is_empty() {
            return (1, HashMap::new());
        }

        let mut results: HashMap<String, OwnedValue> = HashMap::new();
        if let Ok(val) = OwnedValue::try_from(Value::from(uris)) {
            results.insert("uris".to_owned(), val);
        }
        if matches!(request.mode, ChooserMode::Open { .. }) {
            results.insert("writable".to_owned(), OwnedValue::from(true));
        }
        if !matches!(request.mode, ChooserMode::SaveFiles { .. })
            && let Some(ix) = filter_index
            && let Some(filter) = request.filters.get(ix)
            && let Some(val) = encode_filter_value(filter)
        {
            results.insert("current_filter".to_owned(), val);
        }
        (0, results)
    }
}

fn spawn_chooser_ui(
    request: &ChooserRequest,
    child_pid: &AtomicI32,
    aborted: &AtomicBool,
) -> Option<ChooserResponse> {
    if aborted.load(Ordering::Acquire) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let payload = serde_json::to_string(request).ok()?;
    let mut child = match Command::new(&exe)
        .arg(CHOOSER_ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            log::error!("failed to spawn {} {CHOOSER_ARG}: {err}", exe.display());
            return None;
        }
    };

    if let Ok(pid) = i32::try_from(child.id()) {
        child_pid.store(pid, Ordering::Release);
    }
    if aborted.load(Ordering::Acquire) {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }

    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{payload}");
        let _ = stdin.flush();
    }

    let mut reply = None;
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(parsed) = serde_json::from_str::<ChooserResponse>(line.trim()) {
                reply = Some(parsed);
                break;
            }
        }
    }
    let _ = child.wait();
    child_pid.store(0, Ordering::Release);
    crate::linux::process::trim_memory();
    reply
}

#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl FileChooserPortal {
    #[zbus(name = "OpenFile")]
    async fn open_file(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        _parent_window: String,
        title: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let multiple = opt_bool(&options, "multiple");
        let directory = opt_bool(&options, "directory");
        let accept_label = opt_string(&options, "accept_label").map(|s| strip_mnemonic(&s));
        let current_folder = opt_path_bytes(&options, "current_folder");
        let (filters, current_filter_index) = parse_filters(&options);
        let request = ChooserRequest {
            title: if title.is_empty() {
                if directory {
                    "Select Folder".to_owned()
                } else {
                    "Open File".to_owned()
                }
            } else {
                title
            },
            app_id,
            accept_label,
            mode: ChooserMode::Open {
                multiple,
                directory,
            },
            current_folder,
            filters,
            current_filter_index,
        };
        self.run_dialog(handle, request).await
    }

    #[zbus(name = "SaveFile")]
    async fn save_file(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        _parent_window: String,
        title: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let accept_label = opt_string(&options, "accept_label").map(|s| strip_mnemonic(&s));
        let current_file = opt_path_bytes(&options, "current_file");
        let current_folder = opt_path_bytes(&options, "current_folder")
            .or_else(|| current_file.as_deref().and_then(|p| p.parent().map(Path::to_path_buf)));
        let current_name = opt_string(&options, "current_name").or_else(|| {
            current_file
                .as_deref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
        });
        let (filters, current_filter_index) = parse_filters(&options);
        let request = ChooserRequest {
            title: if title.is_empty() {
                "Save File".to_owned()
            } else {
                title
            },
            app_id,
            accept_label,
            mode: ChooserMode::Save { current_name },
            current_folder,
            filters,
            current_filter_index,
        };
        self.run_dialog(handle, request).await
    }

    #[zbus(name = "SaveFiles")]
    async fn save_files(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        _parent_window: String,
        title: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let accept_label = opt_string(&options, "accept_label").map(|s| strip_mnemonic(&s));
        let current_folder = opt_path_bytes(&options, "current_folder");
        let files: Vec<String> = options
            .get("files")
            .and_then(|v| Vec::<Vec<u8>>::try_from(v.clone()).ok())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|raw| {
                let p = bytes_to_path(&raw)?;
                Some(p.to_string_lossy().into_owned())
            })
            .collect();
        let request = ChooserRequest {
            title: if title.is_empty() {
                "Save Files".to_owned()
            } else {
                title
            },
            app_id,
            accept_label,
            mode: ChooserMode::SaveFiles { files },
            current_folder,
            filters: Vec::new(),
            current_filter_index: None,
        };
        self.run_dialog(handle, request).await
    }
}

/// Runs `arke --portal-daemon`, serving `org.freedesktop.impl.portal.FileChooser` on the session
/// D-Bus until terminated.
#[must_use]
pub fn run_portal_daemon() -> ExitCode {
    let res: zbus::Result<()> = futures_lite::future::block_on(async {
        // Export `/org/freedesktop/portal/desktop` BEFORE claiming the well-known bus name so
        // queued D-Bus activation calls (e.g. `OpenFile`) never hit `UnknownObject`.
        let conn = zbus::connection::Builder::session()?.build().await?;
        let portal = FileChooserPortal { conn: conn.clone() };
        conn.object_server()
            .at("/org/freedesktop/portal/desktop", portal)
            .await?;
        conn.request_name(PORTAL_BUS_NAME).await?;
        std::future::pending::<()>().await;
        Ok(())
    });
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log::error!("Arke portal daemon failed: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_and_mime_filters_match_case_insensitively() {
        assert!(glob_match_ci("*.png", "Screenshot.PNG"));
        assert!(glob_match_ci("*.[jJ][pP][gG]", "photo.jpg"));
        assert!(!glob_match_ci("*.png", "notes.txt"));
        assert!(glob_match_ci("report_?.pdf", "report_1.pdf"));
        assert!(mime_matches("image/*", "image/png"));
        assert!(!mime_matches("image/*", "text/plain"));
        assert!(mime_matches("application/pdf", "application/pdf"));
    }

    #[test]
    fn mnemonic_and_nul_path_decoding() {
        assert_eq!(strip_mnemonic("_Open"), "Open");
        assert_eq!(strip_mnemonic("Save _As"), "Save As");
        assert_eq!(strip_mnemonic("foo__bar"), "foo_bar");
        assert_eq!(
            bytes_to_path(b"/home/lis/Downloads\0"),
            Some(PathBuf::from("/home/lis/Downloads"))
        );
        assert_eq!(bytes_to_path(b"\0"), None);
    }

    #[test]
    fn dbus_options_and_results_round_trip() {
        let mut options: HashMap<String, OwnedValue> = HashMap::new();
        options.insert("directory".to_owned(), OwnedValue::from(true));
        options.insert("multiple".to_owned(), OwnedValue::from(false));
        options.insert(
            "accept_label".to_owned(),
            OwnedValue::try_from(Value::from("_Select")).unwrap(),
        );
        options.insert(
            "current_folder".to_owned(),
            OwnedValue::try_from(Value::from(b"/home/lis/arke\0".to_vec())).unwrap(),
        );
        let raw_filters: Vec<RawFilter> = vec![(
            "Images".to_owned(),
            vec![(0, "*.png".to_owned()), (1, "image/jpeg".to_owned())],
        )];
        options.insert(
            "filters".to_owned(),
            OwnedValue::try_from(Value::from(raw_filters)).unwrap(),
        );

        assert!(opt_bool(&options, "directory"));
        assert!(!opt_bool(&options, "multiple"));
        assert_eq!(
            opt_string(&options, "accept_label").map(|s| strip_mnemonic(&s)),
            Some("Select".to_owned())
        );
        assert_eq!(
            opt_path_bytes(&options, "current_folder"),
            Some(PathBuf::from("/home/lis/arke"))
        );
        let (filters, cur_ix) = parse_filters(&options);
        assert_eq!(filters.len(), 1);
        assert_eq!(cur_ix, Some(0));
        let encoded_filter = encode_filter_value(&filters[0]).unwrap();
        assert_eq!(encoded_filter.value_signature().to_string(), "(sa(us))");

        let uris = vec!["file:///home/lis/arke".to_owned()];
        let encoded_uris = OwnedValue::try_from(Value::from(uris)).unwrap();
        assert_eq!(encoded_uris.value_signature().to_string(), "as");
    }
}
