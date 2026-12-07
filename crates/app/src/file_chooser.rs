//! Native Arke FileChooser dialog window (`arke --file-chooser`), launched by
//! `arke --portal-daemon` to serve `org.freedesktop.impl.portal.FileChooser` (`OpenFile`,
//! `SaveFile`, `SaveFiles`) for every Wayland/XDG application on Linux.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use arke_core::filetype::{FileKind, file_kind};
use arke_core::format::format_size;
use arke_core::{Entry, EntryKind};
use arke_platform::linux::drives;
use arke_platform::linux::portal_chooser::{ChooserMode, ChooserRequest, ChooserResponse};
use arke_platform::linux::time as linux_time;
use gpui::{
    App, AppContext as _, Bounds, ClickEvent, Context, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement as _, Render, ScrollStrategy, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, TitlebarOptions, UniformListScrollHandle, Window,
    WindowBackgroundAppearance, WindowBounds, WindowDecorations, WindowOptions, div,
    prelude::FluentBuilder as _, px, size, svg, uniform_list,
};
use gpui_platform::application;
use rust_i18n::t;

use crate::assets::{Assets, Icon};
use crate::components::{Button, ButtonSize, ButtonVariant, IconButton};
use crate::explorer::kind_icon;
use crate::settings::SettingsStore;
use crate::text_input::{InputEvent, TextInput};
use crate::theme::{self, UiFont as _};

const CHOOSER_W: f32 = 900.;
const CHOOSER_H: f32 = 600.;
const MIN_W: f32 = 640.;
const MIN_H: f32 = 420.;

struct SidebarPlace {
    label: SharedString,
    path: PathBuf,
    icon: Icon,
}

#[derive(Clone)]
struct ChooserItem {
    name: String,
    path: PathBuf,
    is_dir: bool,
    size: u64,
    modified: Option<SystemTime>,
    kind: FileKind,
}

/// Runs the standalone GPUI FileChooser window (`arke --file-chooser`).
///
/// Reads a JSON [`ChooserRequest`] line from stdin, displays the Arke file dialog, and prints a
/// JSON [`ChooserResponse`] line to stdout before exiting.
pub(crate) fn run() -> std::process::ExitCode {
    let request = read_request();
    let responded = Arc::new(AtomicBool::new(false));
    let finish_flag = Arc::clone(&responded);

    let app = application().with_assets(Assets);
    app.run(move |cx: &mut App| {
        crate::text_input::set_edit_labels(crate::cli::edit_label);
        crate::platform::sys::sync_ui_settings(cx);
        let store = SettingsStore::init(crate::settings::default_path(), cx);
        crate::follow_settings::follow_language_setting(&store, cx);
        crate::text_input::bind_keys(cx);

        let bounds = Bounds::centered(None, size(px(CHOOSER_W), px(CHOOSER_H)), cx);
        let title = request.title.clone();
        let req_for_view = request.clone();
        let flag_for_view = Arc::clone(&finish_flag);
        let flag_for_close = Arc::clone(&finish_flag);

        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(title.into()),
                    appears_transparent: true,
                    ..Default::default()
                }),
                focus: true,
                window_min_size: Some(size(px(MIN_W), px(MIN_H))),
                window_background: WindowBackgroundAppearance::Opaque,
                app_id: Some("arke-file-chooser".into()),
                window_decorations: Some(WindowDecorations::Client),
                ..Default::default()
            },
            move |window, cx| {
                crate::workspace::apply_theme(window, cx);
                window.on_window_should_close(cx, move |_, cx| {
                    emit_once(&flag_for_close, &ChooserResponse::Cancelled);
                    cx.quit();
                    true
                });
                cx.new(|cx| FileChooserView::new(req_for_view, flag_for_view, window, cx))
            },
        );
        if opened.is_err() {
            emit_once(&finish_flag, &ChooserResponse::Cancelled);
            cx.quit();
        }
    });

    emit_once(&responded, &ChooserResponse::Cancelled);
    std::process::ExitCode::SUCCESS
}

fn read_request() -> ChooserRequest {
    let mut line = String::new();
    let _ = io::stdin().lock().read_line(&mut line);
    if !line.trim().is_empty()
        && let Ok(req) = serde_json::from_str::<ChooserRequest>(line.trim())
    {
        return req;
    }
    ChooserRequest {
        title: "Open File".to_owned(),
        app_id: String::new(),
        accept_label: None,
        mode: ChooserMode::Open {
            multiple: false,
            directory: false,
        },
        current_folder: arke_platform::paths::home_dir(),
        filters: Vec::new(),
        current_filter_index: None,
    }
}

fn emit_once(responded: &AtomicBool, response: &ChooserResponse) {
    if !responded.swap(true, Ordering::AcqRel)
        && let Ok(json) = serde_json::to_string(response)
    {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{json}");
        let _ = out.flush();
    }
}

fn build_sidebar_places() -> Vec<SidebarPlace> {
    let mut places = Vec::new();
    let xdg = drives::xdg_user_dirs();
    let mut push = |opt: Option<PathBuf>, label: String, icon: Icon| {
        if let Some(path) = opt
            && path.is_dir()
            && !places.iter().any(|p: &SidebarPlace| p.path == path)
        {
            places.push(SidebarPlace {
                label: label.into(),
                path,
                icon,
            });
        }
    };
    push(xdg.home, t!("place.profile").into_owned(), Icon::KfHome);
    push(
        xdg.desktop,
        t!("place.desktop").into_owned(),
        Icon::KfDesktop,
    );
    push(
        xdg.downloads,
        t!("place.downloads").into_owned(),
        Icon::KfDownload,
    );
    push(
        xdg.documents,
        t!("place.documents").into_owned(),
        Icon::KfDocuments,
    );
    push(
        xdg.pictures,
        t!("place.pictures").into_owned(),
        Icon::KfPictures,
    );
    push(xdg.music, t!("place.music").into_owned(), Icon::KfMusic);
    push(xdg.videos, t!("place.videos").into_owned(), Icon::KfVideos);

    let labels = drives::block_labels();
    let mut seen_mounts = Vec::new();
    let mut seen_block_roots: Vec<(PathBuf, String)> = Vec::new();
    for m in drives::read_mounts() {
        if !m.is_user_visible() || seen_mounts.contains(&m.mount_point) {
            continue;
        }
        if m.source.starts_with("/dev/") {
            let key = (
                fs::canonicalize(&m.source).unwrap_or_else(|_| PathBuf::from(&m.source)),
                m.fs_root.clone(),
            );
            if seen_block_roots.contains(&key) {
                continue;
            }
            seen_block_roots.push(key);
        }
        seen_mounts.push(m.mount_point.clone());
        let icon = if m.is_network() {
            Icon::NetDrive
        } else {
            Icon::Drive
        };
        let label = drives::mount_label(&m, &labels);
        places.push(SidebarPlace {
            label: label.into(),
            path: m.mount_point,
            icon,
        });
    }
    places
}

fn resolve_initial_dir(req: &ChooserRequest) -> PathBuf {
    if let Some(dir) = &req.current_folder
        && dir.is_dir()
    {
        return dir.clone();
    }
    arke_platform::paths::home_dir()
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from("/"))
}

struct FileChooserView {
    request: ChooserRequest,
    responded: Arc<AtomicBool>,
    focus_handle: FocusHandle,
    places: Vec<SidebarPlace>,
    current_dir: PathBuf,
    history: Vec<PathBuf>,
    history_ix: usize,
    all_items: Vec<ChooserItem>,
    visible_items: Vec<ChooserItem>,
    selected: BTreeSet<usize>,
    cursor: Option<usize>,
    show_hidden: bool,
    /// `Some(ix)` selects `request.filters[ix]`; `None` means "All Files (*)".
    active_filter: Option<usize>,
    path_input: Entity<TextInput>,
    search_input: Entity<TextInput>,
    name_input: Entity<TextInput>,
    new_folder_input: Option<Entity<TextInput>>,
    confirm_overwrite: Option<PathBuf>,
    error_banner: Option<SharedString>,
    list_scroll: UniformListScrollHandle,
    _subs: Vec<Subscription>,
}

impl Focusable for FileChooserView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl FileChooserView {
    fn new(
        request: ChooserRequest,
        responded: Arc<AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let current_dir = resolve_initial_dir(&request);
        let places = build_sidebar_places();
        let active_filter = request.current_filter_index.filter(|&i| i < request.filters.len());

        let path_input = cx.new(|cx| {
            let mut input = TextInput::new(t!("path.placeholder").to_string(), cx);
            input.set_text(current_dir.display().to_string(), cx);
            input
        });
        let search_input = cx.new(|cx| TextInput::new(t!("filter.placeholder").to_string(), cx));
        let initial_name = match &request.mode {
            ChooserMode::Save { current_name } => current_name.clone().unwrap_or_default(),
            _ => String::new(),
        };
        let name_input = cx.new(|cx| {
            let mut input = TextInput::new("filename", cx);
            if !initial_name.is_empty() {
                input.set_text(initial_name, cx);
            }
            input
        });

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(
            &path_input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Confirm => {
                    let raw = input.read(cx).text().trim().to_owned();
                    let target = expand_tilde(&raw);
                    if target.is_dir() {
                        this.navigate_to(target, true, cx);
                        window.focus(&this.focus_handle, cx);
                    } else if target.is_file()
                        && let Some(parent) = target.parent()
                    {
                        this.navigate_to(parent.to_path_buf(), true, cx);
                        if matches!(this.request.mode, ChooserMode::Save { .. })
                            && let Some(name) = target.file_name()
                        {
                            this.name_input.update(cx, |n, cx| {
                                n.set_text(name.to_string_lossy().into_owned(), cx);
                            });
                        }
                    } else {
                        this.error_banner =
                            Some(format!("Folder not found: {}", target.display()).into());
                        cx.notify();
                    }
                }
                InputEvent::Cancel => {
                    let dir = this.current_dir.display().to_string();
                    this.path_input.update(cx, |p, cx| p.set_text(dir, cx));
                    window.focus(&this.focus_handle, cx);
                }
                InputEvent::Changed => {}
            },
        ));
        subs.push(cx.subscribe_in(
            &search_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Changed => {
                    this.rebuild_visible(cx);
                }
                InputEvent::Cancel => {
                    this.search_input.update(cx, |s, cx| s.set_text("", cx));
                    this.rebuild_visible(cx);
                    window.focus(&this.focus_handle, cx);
                }
                InputEvent::Confirm => {
                    window.focus(&this.focus_handle, cx);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &name_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Confirm => {
                    this.accept(window, cx);
                }
                InputEvent::Cancel => {
                    this.cancel(window, cx);
                }
                InputEvent::Changed => {
                    this.confirm_overwrite = None;
                    this.error_banner = None;
                    cx.notify();
                }
            },
        ));

        let settings_store = SettingsStore::global(cx);
        subs.push(cx.observe_in(&settings_store, window, |_, _, window, cx| {
            crate::workspace::apply_theme(window, cx);
            cx.notify();
        }));

        let focus_handle = cx.focus_handle();
        let mut view = Self {
            request,
            responded,
            focus_handle: focus_handle.clone(),
            places,
            history: vec![current_dir.clone()],
            history_ix: 0,
            current_dir,
            all_items: Vec::new(),
            visible_items: Vec::new(),
            selected: BTreeSet::new(),
            cursor: None,
            show_hidden: false,
            active_filter,
            path_input,
            search_input,
            name_input: name_input.clone(),
            new_folder_input: None,
            confirm_overwrite: None,
            error_banner: None,
            list_scroll: UniformListScrollHandle::new(),
            _subs: subs,
        };
        view.load_dir(cx);
        if matches!(view.request.mode, ChooserMode::Save { .. }) {
            let nf = name_input.read(cx).focus_handle(cx);
            window.focus(&nf, cx);
            name_input.update(cx, |n, cx| n.select_all_text(cx));
        } else {
            window.focus(&focus_handle, cx);
        }
        view
    }

    fn load_dir(&mut self, cx: &mut Context<Self>) {
        self.all_items.clear();
        self.selected.clear();
        self.cursor = None;
        self.confirm_overwrite = None;
        self.error_banner = None;

        let rd = match fs::read_dir(&self.current_dir) {
            Ok(rd) => rd,
            Err(err) => {
                self.error_banner = Some(err.to_string().into());
                self.visible_items.clear();
                cx.notify();
                return;
            }
        };

        let mut items = Vec::new();
        for dir_entry in rd.flatten() {
            let name = dir_entry.file_name().to_string_lossy().into_owned();
            let path = dir_entry.path();
            let meta = fs::metadata(&path).or_else(|_| dir_entry.metadata()).ok();
            let is_dir = meta.as_ref().is_some_and(fs::Metadata::is_dir);
            let size = meta.as_ref().map_or(0, fs::Metadata::len);
            let modified = meta.as_ref().and_then(|m| m.modified().ok());
            let entry = Entry::new(
                name.as_str(),
                if is_dir {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                },
                if is_dir { 0 } else { size },
                modified,
                0,
            );
            let kind = file_kind(&entry);
            items.push(ChooserItem {
                name,
                path,
                is_dir,
                size,
                modified,
                kind,
            });
        }
        items.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
        self.all_items = items;
        self.rebuild_visible(cx);
    }

    fn rebuild_visible(&mut self, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).text().trim().to_ascii_lowercase();
        let dir_only = matches!(
            self.request.mode,
            ChooserMode::Open {
                directory: true,
                ..
            } | ChooserMode::SaveFiles { .. }
        );
        let filter = self
            .active_filter
            .and_then(|ix| self.request.filters.get(ix));

        self.visible_items = self
            .all_items
            .iter()
            .filter(|item| {
                if !self.show_hidden && item.name.starts_with('.') {
                    return false;
                }
                if !query.is_empty() && !item.name.to_ascii_lowercase().contains(&query) {
                    return false;
                }
                if dir_only && !item.is_dir {
                    return false;
                }
                if !item.is_dir
                    && let Some(f) = filter
                    && !f.matches(&item.path)
                {
                    return false;
                }
                true
            })
            .cloned()
            .collect();
        self.selected.clear();
        self.cursor = None;
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn navigate_to(&mut self, dir: PathBuf, record: bool, cx: &mut Context<Self>) {
        if !dir.is_dir() {
            return;
        }
        if record && self.current_dir != dir {
            self.history.truncate(self.history_ix + 1);
            self.history.push(dir.clone());
            self.history_ix = self.history.len() - 1;
        }
        self.current_dir = dir;
        let display = self.current_dir.display().to_string();
        self.path_input.update(cx, |p, cx| p.set_text(display, cx));
        self.search_input.update(cx, |s, cx| s.set_text("", cx));
        self.load_dir(cx);
    }

    fn go_back(&mut self, cx: &mut Context<Self>) {
        if self.history_ix > 0 {
            self.history_ix -= 1;
            let target = self.history[self.history_ix].clone();
            self.navigate_to(target, false, cx);
        }
    }

    fn go_forward(&mut self, cx: &mut Context<Self>) {
        if self.history_ix + 1 < self.history.len() {
            self.history_ix += 1;
            let target = self.history[self.history_ix].clone();
            self.navigate_to(target, false, cx);
        }
    }

    fn go_up(&mut self, cx: &mut Context<Self>) {
        if let Some(parent) = self.current_dir.parent() {
            self.navigate_to(parent.to_path_buf(), true, cx);
        }
    }

    fn start_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| TextInput::new(t!("menu.new_folder").to_string(), cx));
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, entity, event: &InputEvent, window, cx| match event {
                InputEvent::Confirm => {
                    let name = entity.read(cx).text().trim().to_owned();
                    this.new_folder_input = None;
                    if !name.is_empty() && !name.contains('/') && name != "." && name != ".." {
                        let path = this.current_dir.join(&name);
                        match fs::create_dir(&path) {
                            Ok(()) => this.navigate_to(path, true, cx),
                            Err(err) => {
                                this.error_banner = Some(err.to_string().into());
                                cx.notify();
                            }
                        }
                    } else {
                        cx.notify();
                    }
                    window.focus(&this.focus_handle, cx);
                }
                InputEvent::Cancel => {
                    this.new_folder_input = None;
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                }
                InputEvent::Changed => {}
            },
        );
        self._subs.push(sub);
        let fh = input.read(cx).focus_handle(cx);
        self.new_folder_input = Some(input);
        window.focus(&fh, cx);
        cx.notify();
    }

    fn cycle_filter(&mut self, cx: &mut Context<Self>) {
        if self.request.filters.is_empty() {
            return;
        }
        self.active_filter = match self.active_filter {
            Some(ix) if ix + 1 < self.request.filters.len() => Some(ix + 1),
            Some(_) => None,
            None => Some(0),
        };
        self.rebuild_visible(cx);
    }

    fn select_row(&mut self, ix: usize, modifiers: gpui::Modifiers, cx: &mut Context<Self>) {
        let allow_multi = matches!(
            self.request.mode,
            ChooserMode::Open { multiple: true, .. }
        );
        if allow_multi && modifiers.shift && let Some(anchor) = self.cursor {
            let (lo, hi) = if anchor <= ix { (anchor, ix) } else { (ix, anchor) };
            if !modifiers.control {
                self.selected.clear();
            }
            for i in lo..=hi {
                self.selected.insert(i);
            }
        } else if allow_multi && modifiers.control {
            if !self.selected.remove(&ix) {
                self.selected.insert(ix);
            }
            self.cursor = Some(ix);
        } else {
            self.selected.clear();
            self.selected.insert(ix);
            self.cursor = Some(ix);
        }

        if matches!(self.request.mode, ChooserMode::Save { .. })
            && let Some(item) = self.visible_items.get(ix)
            && !item.is_dir
        {
            let name = item.name.clone();
            self.name_input.update(cx, |n, cx| n.set_text(name, cx));
            self.confirm_overwrite = None;
        }
        self.error_banner = None;
        cx.notify();
    }

    fn activate_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.visible_items.get(ix).cloned() else {
            return;
        };
        if item.is_dir {
            self.navigate_to(item.path, true, cx);
            return;
        }
        match &self.request.mode {
            ChooserMode::Open {
                directory: false, ..
            } => {
                self.finish(vec![item.path], window, cx);
            }
            ChooserMode::Save { .. } => {
                self.name_input
                    .update(cx, |n, cx| n.set_text(item.name, cx));
                self.accept(window, cx);
            }
            _ => {}
        }
    }

    fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.request.mode {
            ChooserMode::Open {
                directory: false, ..
            } => {
                let mut files = Vec::new();
                let mut single_dir: Option<PathBuf> = None;
                for &ix in &self.selected {
                    if let Some(item) = self.visible_items.get(ix) {
                        if item.is_dir {
                            if self.selected.len() == 1 {
                                single_dir = Some(item.path.clone());
                            }
                        } else {
                            files.push(item.path.clone());
                        }
                    }
                }
                if !files.is_empty() {
                    self.finish(files, window, cx);
                } else if let Some(dir) = single_dir {
                    self.navigate_to(dir, true, cx);
                }
            }
            ChooserMode::Open {
                directory: true, ..
            } => {
                let dirs: Vec<PathBuf> = self
                    .selected
                    .iter()
                    .filter_map(|&ix| self.visible_items.get(ix))
                    .filter(|item| item.is_dir)
                    .map(|item| item.path.clone())
                    .collect();
                if dirs.is_empty() {
                    self.finish(vec![self.current_dir.clone()], window, cx);
                } else {
                    self.finish(dirs, window, cx);
                }
            }
            ChooserMode::Save { .. } => {
                let raw_name = self.name_input.read(cx).text().trim().to_owned();
                if raw_name.is_empty() || raw_name == "." || raw_name == ".." {
                    self.error_banner = Some("Please enter a file name.".into());
                    cx.notify();
                    return;
                }
                let target = if raw_name.starts_with('/') || raw_name.starts_with('~') {
                    expand_tilde(&raw_name)
                } else {
                    self.current_dir.join(&raw_name)
                };
                if target.is_dir() {
                    self.navigate_to(target, true, cx);
                    return;
                }
                if target.exists() && self.confirm_overwrite.as_ref() != Some(&target) {
                    self.confirm_overwrite = Some(target);
                    cx.notify();
                    return;
                }
                self.finish(vec![target], window, cx);
            }
            ChooserMode::SaveFiles { files } => {
                let dest_dir = self
                    .selected
                    .iter()
                    .filter_map(|&ix| self.visible_items.get(ix))
                    .find(|item| item.is_dir)
                    .map_or_else(|| self.current_dir.clone(), |item| item.path.clone());
                let paths: Vec<PathBuf> = if files.is_empty() {
                    vec![dest_dir]
                } else {
                    files.iter().map(|name| dest_dir.join(name)).collect()
                };
                self.finish(paths, window, cx);
            }
        }
    }

    fn finish(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        emit_once(
            &self.responded,
            &ChooserResponse::Accepted {
                paths,
                filter_index: self.active_filter,
            },
        );
        window.remove_window();
        cx.quit();
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        emit_once(&self.responded, &ChooserResponse::Cancelled);
        window.remove_window();
        cx.quit();
    }

    fn can_accept(&self, cx: &Context<Self>) -> bool {
        match &self.request.mode {
            ChooserMode::Open {
                directory: false, ..
            } => !self.selected.is_empty(),
            ChooserMode::Open {
                directory: true, ..
            }
            | ChooserMode::SaveFiles { .. } => true,
            ChooserMode::Save { .. } => !self.name_input.read(cx).text().trim().is_empty(),
        }
    }

    fn accept_button_label(&self) -> String {
        if self.confirm_overwrite.is_some() {
            return t!("conflict.replace").into_owned();
        }
        if let Some(label) = &self.request.accept_label {
            return label.clone();
        }
        match &self.request.mode {
            ChooserMode::Open { .. } => t!("menu.open").into_owned(),
            ChooserMode::Save { .. } | ChooserMode::SaveFiles { .. } => {
                t!("workspaces.save").into_owned()
            }
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        if mods.control && key.eq_ignore_ascii_case("h") {
            self.show_hidden = !self.show_hidden;
            self.rebuild_visible(cx);
            return;
        }
        if mods.control && key.eq_ignore_ascii_case("l") {
            let fh = self.path_input.read(cx).focus_handle(cx);
            window.focus(&fh, cx);
            self.path_input.update(cx, |p, cx| p.select_all_text(cx));
            return;
        }
        match key {
            "escape" => self.cancel(window, cx),
            "backspace" => self.go_up(cx),
            "enter" => {
                if self.selected.len() == 1
                    && let Some(&ix) = self.selected.iter().next()
                {
                    self.activate_row(ix, window, cx);
                } else {
                    self.accept(window, cx);
                }
            }
            "up" => {
                if !self.visible_items.is_empty() {
                    let next = self.cursor.map_or(0, |c| c.saturating_sub(1));
                    self.select_row(next, gpui::Modifiers::none(), cx);
                    self.list_scroll
                        .scroll_to_item(next, ScrollStrategy::Nearest);
                }
            }
            "down" => {
                if !self.visible_items.is_empty() {
                    let max = self.visible_items.len() - 1;
                    let next = self.cursor.map_or(0, |c| (c + 1).min(max));
                    self.select_row(next, gpui::Modifiers::none(), cx);
                    self.list_scroll
                        .scroll_to_item(next, ScrollStrategy::Nearest);
                }
            }
            _ => {}
        }
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = arke_platform::paths::home_dir()
    {
        return home.join(rest);
    }
    if raw == "~"
        && let Some(home) = arke_platform::paths::home_dir()
    {
        return home;
    }
    PathBuf::from(raw)
}

impl Render for FileChooserView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let can_back = self.history_ix > 0;
        let can_fwd = self.history_ix + 1 < self.history.len();
        let can_up = self.current_dir.parent().is_some();
        let is_save = matches!(self.request.mode, ChooserMode::Save { .. });
        let item_count = self.visible_items.len();

        let titlebar = div()
            .h(px(40.))
            .px(theme::s_12())
            .flex()
            .items_center()
            .justify_between()
            .gap(theme::s_8())
            .bg(theme::frame_solid())
            .border_b_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .on_mouse_down(MouseButton::Left, |_, window, _| {
                        window.start_window_move();
                    })
                    .child(
                        svg()
                            .path(Icon::Folder.path())
                            .size(theme::icon())
                            .text_color(theme::signal()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(theme::FW_STRONG)
                            .text_size(theme::fs_14())
                            .text_color(theme::text())
                            .child(self.request.title.clone()),
                    ),
            )
            .child(
                IconButton::new("chooser-close", Icon::Close, t!("window.close"))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.cancel(window, cx);
                    })),
            );

        let toolbar = div()
            .h(px(44.))
            .px(theme::s_8())
            .flex()
            .items_center()
            .gap(theme::s_6())
            .bg(theme::paper())
            .border_b_1()
            .border_color(theme::line())
            .child(
                IconButton::new("chooser-back", Icon::ArrowLeft, t!("nav.back"))
                    .disabled(!can_back)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.go_back(cx))),
            )
            .child(
                IconButton::new("chooser-fwd", Icon::ArrowRight, t!("nav.forward"))
                    .disabled(!can_fwd)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.go_forward(cx))),
            )
            .child(
                IconButton::new("chooser-up", Icon::ArrowUp, t!("nav.up"))
                    .disabled(!can_up)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.go_up(cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(theme::h_ctl_sm())
                    .px(theme::s_8())
                    .flex()
                    .items_center()
                    .rounded(theme::r_8())
                    .bg(theme::surface())
                    .border_1()
                    .border_color(theme::line())
                    .child(self.path_input.clone()),
            )
            .child(
                div()
                    .w(px(190.))
                    .h(theme::h_ctl_sm())
                    .px(theme::s_8())
                    .flex()
                    .items_center()
                    .gap(theme::s_4())
                    .rounded(theme::r_8())
                    .bg(theme::surface())
                    .border_1()
                    .border_color(theme::line())
                    .child(
                        svg()
                            .path(Icon::Search.path())
                            .size(px(13.))
                            .text_color(theme::text_muted()),
                    )
                    .child(div().flex_1().min_w_0().child(self.search_input.clone())),
            )
            .child(
                IconButton::new("chooser-new-folder", Icon::FolderPlus, t!("menu.new_folder"))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.start_new_folder(window, cx);
                    })),
            )
            .child(
                Button::new("chooser-hidden", ".*")
                    .variant(if self.show_hidden {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.show_hidden = !this.show_hidden;
                        this.rebuild_visible(cx);
                    })),
            );

        let sidebar = div()
            .id("chooser-sidebar")
            .w(px(200.))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .py(theme::s_8())
            .px(theme::s_8())
            .bg(theme::frame_solid())
            .border_r_1()
            .border_color(theme::line())
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(self.places.iter().enumerate().map(|(ix, place)| {
                let active = self.current_dir == place.path;
                let path = place.path.clone();
                div()
                    .id(("chooser-place", ix))
                    .h(px(32.))
                    .px(theme::s_8())
                    .rounded(theme::r_8())
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .cursor_pointer()
                    .when(active, |d| d.bg(theme::wash_strong()))
                    .when(!active, |d| d.hover(|s| s.bg(theme::wash())))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.navigate_to(path.clone(), true, cx);
                    }))
                    .child(
                        svg()
                            .path(place.icon.path())
                            .size(theme::icon())
                            .text_color(if active {
                                theme::signal()
                            } else {
                                theme::text_muted()
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(theme::fs_13())
                            .text_color(theme::text())
                            .child(place.label.clone()),
                    )
            }));

        let list = uniform_list(
            "chooser-list",
            item_count,
            cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                range
                    .map(|ix| {
                        let item = &this.visible_items[ix];
                        let is_selected = this.selected.contains(&ix);
                        let size_text = if item.is_dir {
                            String::new()
                        } else {
                            format_size(item.size)
                        };
                        let date_text = item
                            .modified
                            .map(linux_time::format_time)
                            .unwrap_or_default();
                        div()
                            .id(("chooser-row", ix))
                            .h(px(32.))
                            .px(theme::s_12())
                            .mx(theme::s_4())
                            .rounded(theme::r_row())
                            .flex()
                            .items_center()
                            .gap(theme::s_8())
                            .cursor_pointer()
                            .when(is_selected, |d| d.bg(theme::wash_strong()))
                            .when(!is_selected, |d| d.hover(|s| s.bg(theme::wash())))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                                    window.focus(&this.focus_handle, cx);
                                    this.select_row(ix, e.modifiers, cx);
                                    if e.click_count >= 2 {
                                        this.activate_row(ix, window, cx);
                                    }
                                }),
                            )
                            .child(kind_icon(item.kind, theme::icon()))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(theme::fs_13())
                                    .text_color(theme::text())
                                    .child(item.name.clone()),
                            )
                            .child(
                                div()
                                    .w(px(84.))
                                    .flex_none()
                                    .text_right()
                                    .text_size(theme::fs_12())
                                    .text_color(theme::text_muted())
                                    .child(size_text),
                            )
                            .child(
                                div()
                                    .w(px(136.))
                                    .flex_none()
                                    .text_right()
                                    .text_size(theme::fs_12())
                                    .text_color(theme::text_subtle())
                                    .child(date_text),
                            )
                            .into_any_element()
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.list_scroll)
        .flex_1()
        .h_full()
        .py(theme::s_4());

        let new_folder_bar = self.new_folder_input.as_ref().map(|input| {
            div()
                .px(theme::s_12())
                .py(theme::s_6())
                .flex()
                .items_center()
                .gap(theme::s_8())
                .bg(theme::surface())
                .border_b_1()
                .border_color(theme::line())
                .child(
                    div()
                        .text_size(theme::fs_13())
                        .text_color(theme::text_muted())
                        .child(format!("{}:", t!("menu.new_folder"))),
                )
                .child(
                    div()
                        .flex_1()
                        .h(theme::h_ctl_sm())
                        .px(theme::s_8())
                        .flex()
                        .items_center()
                        .rounded(theme::r_8())
                        .bg(theme::paper())
                        .border_1()
                        .border_color(theme::line_strong())
                        .child(input.clone()),
                )
        });

        let banner = self
            .confirm_overwrite
            .as_ref()
            .map(|path| {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                t!(
                    "conflict.one",
                    dest = self.current_dir.display().to_string(),
                    name = name
                )
                .into_owned()
            })
            .or_else(|| self.error_banner.as_ref().map(ToString::to_string));

        let filter_button = (!self.request.filters.is_empty()).then(|| {
            let label = match self.active_filter {
                Some(ix) => self
                    .request
                    .filters
                    .get(ix)
                    .map_or_else(|| "All Files (*)".to_owned(), |f| f.name.clone()),
                None => "All Files (*)".to_owned(),
            };
            Button::new("chooser-filter", label)
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Regular)
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.cycle_filter(cx)))
        });

        let summary: SharedString = match &self.request.mode {
            ChooserMode::Save { .. } => SharedString::default(),
            ChooserMode::Open {
                directory: true, ..
            } => {
                if let Some(&ix) = self.selected.iter().next()
                    && let Some(item) = self.visible_items.get(ix)
                {
                    item.name.clone().into()
                } else {
                    self.current_dir.display().to_string().into()
                }
            }
            ChooserMode::SaveFiles { files } => {
                format!("{} -> {}", files.len(), self.current_dir.display()).into()
            }
            ChooserMode::Open {
                directory: false, ..
            } => match self.selected.len() {
                0 => SharedString::default(),
                1 => self
                    .selected
                    .iter()
                    .next()
                    .and_then(|&ix| self.visible_items.get(ix))
                    .map(|i| i.name.clone().into())
                    .unwrap_or_default(),
                n => format!("{n} selected").into(),
            },
        };

        let footer = div()
            .px(theme::s_12())
            .py(theme::s_8())
            .bg(theme::frame_solid())
            .border_t_1()
            .border_color(theme::line())
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .when_some(banner, |d, msg| {
                d.child(
                    div()
                        .px(theme::s_8())
                        .py(theme::s_6())
                        .rounded(theme::r_8())
                        .bg(theme::danger_surface())
                        .text_size(theme::fs_12())
                        .text_color(theme::danger())
                        .child(msg),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .when(is_save, |d| {
                        d.child(
                            div()
                                .flex_1()
                                .h(theme::h_ctl())
                                .px(theme::s_8())
                                .flex()
                                .items_center()
                                .rounded(theme::r_8())
                                .bg(theme::surface())
                                .border_1()
                                .border_color(theme::line_strong())
                                .child(self.name_input.clone()),
                        )
                    })
                    .when(!is_save, |d| {
                        d.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(theme::fs_13())
                                .text_color(theme::text_muted())
                                .child(summary),
                        )
                    })
                    .children(filter_button)
                    .child(
                        Button::new("chooser-cancel", t!("confirm.cancel").into_owned())
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Regular)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.cancel(window, cx);
                            })),
                    )
                    .child(
                        Button::new("chooser-accept", self.accept_button_label())
                            .variant(if self.confirm_overwrite.is_some() {
                                ButtonVariant::Danger
                            } else {
                                ButtonVariant::Primary
                            })
                            .size(ButtonSize::Regular)
                            .disabled(!self.can_accept(cx))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.accept(window, cx);
                            })),
                    ),
            );

        div()
            .id("file-chooser-root")
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::paper())
            .text_color(theme::text())
            .ui_font()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .child(titlebar)
            .child(toolbar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(sidebar)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .bg(theme::paper())
                            .children(new_folder_bar)
                            .child(list),
                    ),
            )
            .child(footer)
    }
}
