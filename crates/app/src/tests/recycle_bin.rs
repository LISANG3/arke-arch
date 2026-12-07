//! GPUI tests: the Recycle Bin page: restoring, purging and emptying.

use super::screen::{self, Node, Screen};
use super::*;

/// Sizes the window to show the page and connects a screen reader to it.
pub(super) fn read_bin(cx: &mut VisualTestContext) {
    cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(900.)));
    screen::connect(cx);
}

/// The Recycle Bin page, which a screen reader finds as a list named after it.
fn bin_list(screen: &Screen) -> Node<'_> {
    let title = t!("recycle.title");
    screen
        .with_role("ListBox")
        .find(|l| l.label() == title)
        .expect("the Recycle Bin is shown")
}

/// The item's name a row is read with, before its details.
fn row_name(row: &Node<'_>) -> String {
    row.label()
        .split(", ")
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// The page's nodes with `role`, in order.
fn bin_nodes(cx: &mut VisualTestContext, role: &str) -> Vec<(String, Option<bool>)> {
    let screen = Screen::read(cx);
    bin_list(&screen)
        .descendants()
        .iter()
        .filter(|n| n.role() == role)
        .map(|n| (n.label().to_owned(), n.selected()))
        .collect()
}

/// The names in the rows shown, top to bottom.
pub(super) fn bin_rows(cx: &mut VisualTestContext) -> Vec<String> {
    let screen = Screen::read(cx);
    bin_list(&screen)
        .descendants()
        .iter()
        .filter(|n| n.role() == "ListBoxOption")
        .map(row_name)
        .collect()
}

/// The names of the rows selected, top to bottom.
pub(super) fn bin_selected(cx: &mut VisualTestContext) -> Vec<String> {
    let screen = Screen::read(cx);
    bin_list(&screen)
        .descendants()
        .iter()
        .filter(|n| n.role() == "ListBoxOption" && n.selected() == Some(true))
        .map(row_name)
        .collect()
}

/// How many rows the list has, drawn or not.
pub(super) fn bin_count(cx: &mut VisualTestContext) -> u64 {
    let screen = Screen::read(cx);
    bin_list(&screen).json()["aria"]["size_of_set"]
        .as_u64()
        .unwrap_or_default()
}

/// Whether the list (or a row in it) has the keyboard.
pub(super) fn bin_focused(cx: &mut VisualTestContext) -> bool {
    let screen = Screen::read(cx);
    let list = bin_list(&screen);
    screen
        .focused()
        .is_some_and(|f| f.id() == list.id() || list.descendants().iter().any(|n| n.id() == f.id()))
}

/// The command bar's status line.
pub(super) fn bin_status(cx: &mut VisualTestContext) -> String {
    bin_nodes(cx, "Label")
        .into_iter()
        .next()
        .map_or_else(Default::default, |(label, _)| label)
}

/// The message shown in place of the rows (loading, empty, unreadable), if any.
fn bin_message(cx: &mut VisualTestContext) -> Option<String> {
    bin_nodes(cx, "Label")
        .into_iter()
        .nth(1)
        .map(|(label, _)| label)
}

/// The page's error toasts.
fn bin_alerts(cx: &mut VisualTestContext) -> Vec<String> {
    bin_nodes(cx, "Alert")
        .into_iter()
        .map(|(label, _)| label)
        .collect()
}

/// Whether a permanent delete runs: the status says so.
fn purging(cx: &mut VisualTestContext) -> bool {
    bin_status(cx) == t!("recycle.purging")
}

/// Presses the page's control labelled `name`, as a screen reader's "click" does.
fn press_in_bin(cx: &mut VisualTestContext, role: &str, name: &str) {
    let id = {
        let screen = Screen::read(cx);
        bin_list(&screen)
            .descendants()
            .into_iter()
            .find(|n| n.role() == role && (n.label() == name || row_name(n) == name))
            .unwrap_or_else(|| panic!("no {role} {name:?} on the page"))
            .id()
    };
    cx.simulate_a11y_action(id, gpui::AccessibleAction::Click);
    cx.run_until_parked();
}

/// Presses the command bar button labelled `name`; whether a confirmation opened.
fn press(cx: &mut VisualTestContext, name: &str) -> bool {
    press_in_bin(cx, "Button", name);
    asking(cx)
}

/// Clicks the row of `name`, which selects it alone.
fn click_row(cx: &mut VisualTestContext, name: &str) {
    press_in_bin(cx, "ListBoxOption", name);
}

/// Whether a confirmation is open.
fn asking(cx: &mut VisualTestContext) -> bool {
    Screen::read(cx).with_role("AlertDialog").next().is_some()
}

/// Answers the open confirmation: its OK button, or Cancel.
fn answer(cx: &mut VisualTestContext, yes: bool) {
    let cancel = t!("confirm.cancel");
    let id = {
        let screen = Screen::read(cx);
        let dialog = screen
            .with_role("AlertDialog")
            .next()
            .expect("a confirmation is open");
        dialog
            .descendants()
            .into_iter()
            .find(|n| n.role() == "Button" && (n.label() == cancel) != yes)
            .expect("the confirmation's buttons")
            .id()
    };
    cx.simulate_a11y_action(id, gpui::AccessibleAction::Click);
    cx.run_until_parked();
}

/// Whether Restore all and Empty are offered: Empty asks (and is cancelled here).
fn offers_whole_bin(cx: &mut VisualTestContext) -> bool {
    let asks = press(cx, &t!("recycle.empty_bin"));
    if asks {
        answer(cx, false);
    }
    asks
}

/// #285: the Recycle Bin the early path opened is where a File Explorer window on it that comes
/// anyway shows, while that page is open; a folder window doesn't go there, and once the page
/// closed nothing is marked.
#[gpui::test]
fn a_late_recycle_bin_window_shows_in_the_page_opened_early(cx: &mut TestAppContext) {
    use arke_core::takeover::Target;
    let fs = FakeFs::new();
    fs.insert_many(r"C:\home", 1);
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::default(), r"C:\home");
    let first = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &first, "load", loaded(r"C:\home"));
    let merge = |cx: &mut VisualTestContext, target: &Target| {
        cx.update(|window, cx| {
            ws.update(cx, |ws, cx| ws.merge_early(target, Vec::new(), window, cx))
        })
    };
    assert!(!merge(cx, &Target::RecycleBin), "nothing marked yet");
    cx.update(|window, cx| {
        ws.update(cx, |ws, cx| {
            ws.open_external(Target::RecycleBin, Vec::new(), window, cx);
            ws.mark_early(&Target::RecycleBin, cx);
        });
    });
    cx.run_until_parked();
    let tabs = ws.update(cx, |ws, _| ws.tab_views().count());
    assert_eq!(tabs, 2, "the page has a tab of its own");
    cx.update(|window, cx| ws.update(cx, |ws, cx| ws.activate(0, window, cx)));
    assert!(merge(cx, &Target::RecycleBin));
    ws.update(cx, |ws, _| {
        assert_eq!(ws.tab_views().count(), tabs, "no other tab");
        assert_eq!(ws.active, 1, "the page's tab comes forward");
    });
    assert!(!merge(cx, &Target::RecycleBin), "used once");
    assert!(!merge(cx, &Target::Folder(PathBuf::from(r"C:\home"))));
    // Marked again (another launch), then the page closes: the mark goes with it.
    cx.update(|_, cx| ws.update(cx, |ws, cx| ws.mark_early(&Target::RecycleBin, cx)));
    // The page has a tab of its own and nothing before it: Back closes it.
    click_drawn(cx, "back");
    cx.run_until_parked();
    assert!(
        !merge(cx, &Target::RecycleBin),
        "the mark went with the page"
    );
}

/// #285: two tabs of one window marked for the same folder (two quick launches): a late File
/// Explorer window goes to the newest mark, the next to the other, then none is left.
#[gpui::test]
fn the_newest_early_mark_takes_the_late_window(cx: &mut TestAppContext) {
    use arke_core::takeover::Target;
    let fs = FakeFs::new();
    fs.insert_many(r"C:\home", 1);
    fs.insert_many(r"C:\work", 2);
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::default(), r"C:\home");
    let first = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &first, "load", loaded(r"C:\home"));
    let work = Target::Folder(PathBuf::from(r"C:\work"));
    let mut views = Vec::new();
    for at in [1, 2] {
        cx.update(|window, cx| {
            ws.update(cx, |ws, cx| {
                ws.open_tab(PathBuf::from(r"C:\work"), at, true, window, cx);
                ws.mark_early(&work, cx);
            });
        });
        let view = ws.update(cx, |ws, _| ws.active_view().clone());
        wait_until(cx, &view, "work", loaded(r"C:\work"));
        views.push(view);
    }
    cx.update(|window, cx| ws.update(cx, |ws, cx| ws.activate(0, window, cx)));
    let merge = |cx: &mut VisualTestContext| {
        let select = vec![Arc::from("file_000001.txt")];
        cx.update(|window, cx| ws.update(cx, |ws, cx| ws.merge_early(&work, select, window, cx)))
    };
    assert!(merge(cx));
    assert_eq!(ws.update(cx, |ws, _| ws.active), 2, "the newer tab");
    assert_eq!(
        views[1].update(cx, |v, _| selected_names(v)),
        ["file_000001.txt"]
    );
    assert!(views[0].update(cx, |v, _| selected_names(v)).is_empty());
    assert!(merge(cx));
    assert_eq!(ws.update(cx, |ws, _| ws.active), 1, "then the older one");
    assert!(!merge(cx), "both used");
    assert_eq!(ws.update(cx, |ws, _| ws.tab_views().count()), 3);
}

/// Recycle bin page lists items newest first. Restore doesn't ask; permanent delete and empty
/// confirm first and cancel does nothing. The list refreshes afterwards, and neither listing nor
/// operations run on the UI thread.
#[gpui::test]
fn recycle_bin_page_restores_and_purges(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\o", vec![file("a.txt", 1)]);
    let shell = Arc::new(FakeShell::default());
    let item = |name: &str, secs: u64, size: u64| crate::shell::RecycledItem {
        now: format!(r"C:\$Recycle.Bin\S-1\$R{name}"),
        name: name.to_owned(),
        from: PathBuf::from(r"C:\o"),
        deleted: Some(std::time::UNIX_EPOCH + Duration::from_secs(secs)),
        size,
        is_dir: false,
    };
    *shell.recycled.lock() = vec![
        item("old.txt", 100, 1),
        item("new.txt", 300, 2),
        item("mid.txt", 200, 3),
    ];
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::clone(&shell), r"C:\o");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\o"));
    read_bin(cx);
    open_recycle(cx);
    assert!(
        ws.update(cx, |ws, _| ws.recycle_for_test()).is_some(),
        "page should be open"
    );
    let wait_for = |cx: &mut VisualTestContext, what: &str, want: &[&str]| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            let now = bin_rows(cx);
            if now == want {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: {now:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait_for(cx, "items not listed", &["new.txt", "mid.txt", "old.txt"]);
    let (restore, purge) = (t!("recycle.restore"), t!("recycle.purge"));

    // Permanent delete asks first; cancel does nothing.
    click_row(cx, "mid.txt");
    assert!(press(cx, &purge));
    answer(cx, false);
    assert!(shell.purged.lock().is_empty());
    assert_eq!(bin_rows(cx).len(), 3);

    // Confirm: only the selected item is deleted.
    assert!(press(cx, &purge));
    answer(cx, true);
    wait_for(cx, "item not deleted", &["new.txt", "old.txt"]);
    assert_eq!(*shell.purged.lock(), ["mid.txt"]);

    // Restore doesn't ask: back to the original folder.
    click_row(cx, "old.txt");
    assert!(!press(cx, &restore));
    wait_for(cx, "item not restored", &["new.txt"]);
    assert_eq!(
        *shell.undone.lock(),
        [crate::shell::Undo::PutBack(vec![crate::shell::PutBack {
            now: r"C:\$Recycle.Bin\S-1\$Rold.txt".to_owned(),
            parent: PathBuf::from(r"C:\o"),
            name: "old.txt".to_owned(),
        }])]
    );

    // Nothing selected: restore and permanent delete do nothing.
    assert!(bin_selected(cx).is_empty());
    assert!(!press(cx, &purge));
    assert!(!press(cx, &restore));
    cx.run_until_parked();
    assert_eq!(shell.purged.lock().len(), 1);
    assert_eq!(shell.undone.lock().len(), 1);

    // Empty: asks first, then deletes everything.
    assert!(press(cx, &t!("recycle.empty_bin")));
    answer(cx, true);
    wait_for(cx, "bin not emptied", &[]);
    assert_eq!(*shell.purged.lock(), ["mid.txt", "new.txt"]);
}

/// Emptying the bin is Arke's own operation: after Arke's confirmation it runs in the background
/// with a progress toast and an operation center entry, and Cancel in the toast stops it before
/// the next item. What was already deleted is gone; the rest stays listed.
#[gpui::test]
fn emptying_the_bin_shows_progress_and_can_be_cancelled(cx: &mut TestAppContext) {
    use crate::op_center::JobState;
    let shell = Arc::new(FakeShell::default());
    let (gate_tx, gate) = flume::unbounded();
    *shell.purge_gate.lock() = Some(gate);
    let (_, cx) = open_recycle_page(cx, &shell, &["a.txt", "b.txt", "c.txt"]);

    assert!(press(cx, &t!("recycle.empty_bin")));
    answer(cx, true);
    assert!(purging(cx));
    assert_eq!(
        purge_job(cx).map(|(state, ..)| state),
        Some(JobState::Running)
    );
    // The progress toast waits a couple of seconds; a short delete is only in the operation center.
    assert!(cx.debug_bounds("toast-ops-action-0").is_none(), "not yet");
    cx.executor().advance_clock(crate::op_center::TOAST_DELAY);
    cx.run_until_parked();
    assert!(cx.debug_bounds("toast-ops-action-0").is_some(), "Cancel");

    // One item goes; the bar moves (1 of 3).
    gate_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while purge_job(cx).map(|(_, _, done, total)| (done, total)) != Some((1, 3)) {
        assert!(Instant::now() < deadline, "first item: {:?}", purge_job(cx));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(*shell.purged.lock(), ["a.txt"]);

    // Cancel: stops before the next item.
    click_drawn(cx, "toast-ops-action-0");
    for _ in 0..3 {
        gate_tx.send(()).unwrap();
    }
    wait_screen(cx, "stopped", |cx| {
        !purging(cx) && bin_rows(cx) == ["b.txt", "c.txt"]
    });
    assert_eq!(*shell.purged.lock(), ["a.txt"]);
    assert_eq!(
        purge_job(cx).map(|(state, ..)| state),
        Some(JobState::Cancelled)
    );
    let cancelled = t!("ops.cancelled", op = t!("op.delete_permanently")).into_owned();
    assert_eq!(bin_status(cx), cancelled);
    assert_eq!(bin_alerts(cx), Vec::<String>::new());
    assert!(
        cx.debug_bounds("toast-ops-action-0").is_none(),
        "toast gone"
    );
}

/// Items that can't be deleted (a file in use) don't stop the others. The error toast names them
/// and the program holding them, the operation center records the failure, the failed item stays
/// in the bin, and Close dismisses the toast.
#[gpui::test]
fn deleting_from_the_bin_reports_items_that_failed(cx: &mut TestAppContext) {
    use crate::op_center::JobState;
    let shell = Arc::new(FakeShell::default());
    shell.fail_delete.lock().push((
        PathBuf::from(r"C:\o\held.docx"),
        FailReason::InUse,
        vec![crate::shell::Holder {
            app: "Microsoft Word".into(),
            pid: 4242,
        }],
    ));
    let (_, cx) = open_recycle_page(cx, &shell, &["a.txt", "held.docx", "c.txt"]);

    // All three, by Ctrl+A in the list.
    click_row(cx, "a.txt");
    cx.simulate_keystrokes("ctrl-a");
    assert_eq!(bin_selected(cx), ["a.txt", "held.docx", "c.txt"]);
    assert!(press(cx, &t!("recycle.purge")));
    answer(cx, true);
    wait_screen(cx, "deleted the rest", |cx| {
        !purging(cx) && bin_rows(cx) == ["held.docx"]
    });
    assert_eq!(*shell.purged.lock(), ["a.txt", "c.txt"]);
    let failure = bin_alerts(cx).into_iter().next().expect("an error toast");
    assert!(
        failure.contains("held.docx") && failure.contains("Microsoft Word"),
        "{failure}"
    );
    assert!(
        matches!(purge_job(cx), Some((JobState::Failed(why), ..)) if why.contains("held.docx")),
        "{:?}",
        purge_job(cx)
    );

    click_drawn(cx, "recycle-error-action-0");
    assert_eq!(bin_alerts(cx), Vec::<String>::new());
    assert!(cx.debug_bounds("recycle-error-action-0").is_none());
}

/// Closing and reopening the page while the bin empties doesn't forget that it is emptying: the
/// new page shows it running and can't start emptying the same items again, and it shows what is
/// left once it ends.
#[gpui::test]
fn reopening_the_bin_while_it_empties_keeps_it_busy(cx: &mut TestAppContext) {
    let shell = Arc::new(FakeShell::default());
    let (gate_tx, gate) = flume::unbounded();
    *shell.purge_gate.lock() = Some(gate);
    let (ws, cx) = open_recycle_page(cx, &shell, &["a.txt", "b.txt"]);
    assert!(press(cx, &t!("recycle.empty_bin")));
    answer(cx, true);

    // Back leaves the bin for the folder it was opened over, which closes the page.
    click_drawn(cx, "back");
    cx.run_until_parked();
    open_recycle(cx);
    assert!(
        ws.update(cx, |ws, _| ws.recycle_for_test()).is_some(),
        "page should be open again"
    );
    wait_screen(cx, "listed again", |cx| bin_rows(cx) == ["a.txt", "b.txt"]);
    assert!(purging(cx));
    assert!(!offers_whole_bin(cx), "Empty is not offered while emptying");
    assert_eq!(bin_status(cx), t!("recycle.purging"));
    cx.executor().advance_clock(crate::op_center::TOAST_DELAY);
    cx.run_until_parked();
    assert!(cx.debug_bounds("toast-ops-action-0").is_some(), "Cancel");

    for _ in 0..2 {
        gate_tx.send(()).unwrap();
    }
    wait_screen(cx, "emptied", |cx| !purging(cx) && bin_rows(cx).is_empty());
    assert_eq!(*shell.purged.lock(), ["a.txt", "b.txt"], "each item once");
}

/// A drive pulled out under a tab showing the Recycle Bin: the tab's folder moves off the drive,
/// but the Recycle Bin stays open (it used to close, as if the user had navigated away).
#[gpui::test]
fn the_recycle_bin_stays_open_when_its_tabs_drive_is_removed(cx: &mut TestAppContext) {
    let home = std::env::var_os("USERPROFILE").map_or_else(|| PathBuf::from("C:\\"), PathBuf::from);
    let fs = FakeFs::new();
    fs.insert_dir(r"E:\photos", vec![file("a.jpg", 1)]);
    fs.insert_dir(home.clone(), vec![file("b.txt", 1)]);
    let (ws, cx) = setup_workspace(cx, fs, r"E:\photos");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"E:\photos"));
    open_recycle(cx);
    cx.run_until_parked();
    let shown = shown_page;
    let bin = shown(cx);
    assert!(bin.is_some(), "the Recycle Bin shows");

    cx.cx
        .update(|cx| crate::workspace::leave_drive_everywhere(Path::new(r"E:\"), cx));
    let home_str = home.to_string_lossy().into_owned();
    wait_until(cx, &view, "moved off the drive", loaded(&home_str));
    assert_eq!(shown(cx), bin, "the Recycle Bin is still open");
}

/// The folder the Recycle Bin returns to after its tab's drive is removed is the user folder
/// with a clean history: nothing of the drive comes along (Back would open a folder that is gone).
#[gpui::test]
fn the_recycle_bin_tab_keeps_nothing_of_a_removed_drive(cx: &mut TestAppContext) {
    let home = std::env::var_os("USERPROFILE").map_or_else(|| PathBuf::from("C:\\"), PathBuf::from);
    let fs = FakeFs::new();
    fs.insert_dir(r"E:\photos", vec![dir("trip")]);
    fs.insert_dir(r"E:\photos\trip", vec![file("a.jpg", 1)]);
    fs.insert_dir(home.clone(), vec![file("b.txt", 1)]);
    let (ws, cx) = setup_workspace(cx, fs, r"E:\photos");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"E:\photos"));
    view.update(cx, |v, cx| {
        v.navigate(PathBuf::from(r"E:\photos\trip"), NavKind::New, cx);
    });
    wait_until(cx, &view, "trip", loaded(r"E:\photos\trip"));
    assert!(
        view.update(cx, |v, _| v.history.can_go_back()),
        "it has a way back"
    );
    open_recycle(cx);
    cx.run_until_parked();

    cx.cx
        .update(|cx| crate::workspace::leave_drive_everywhere(Path::new(r"E:\"), cx));
    let home_str = home.to_string_lossy().into_owned();
    wait_until(cx, &view, "moved off the drive", loaded(&home_str));
    assert!(shown_page(cx).is_some(), "the Recycle Bin is still open");
    view.update(cx, |v, _| {
        assert!(!v.history.can_go_back(), "no way back to the drive");
        assert!(!v.history.can_go_forward());
    });
}

/// Opens the Recycle Bin page over `C:\o` with `shell`'s fake bin, without waiting for a listing.
fn open_bin_page<'a>(
    cx: &'a mut TestAppContext,
    shell: &Arc<FakeShell>,
) -> (
    Entity<crate::recycle_bin::RecycleBin>,
    &'a mut VisualTestContext,
) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\o", vec![file("a.txt", 1)]);
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::clone(shell), r"C:\o");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\o"));
    read_bin(cx);
    open_recycle(cx);
    let page = ws
        .update(cx, |ws, _| ws.recycle_for_test())
        .expect("page should be open");
    (page, cx)
}

/// Scrolls the Recycle Bin's list to its end with the wheel.
fn scroll_bin_to_end(cx: &mut VisualTestContext) {
    let list = cx
        .debug_bounds("recycle-list")
        .expect("the list is drawn")
        .center();
    cx.simulate_event(gpui::ScrollEvent {
        position: list,
        delta: gpui::ScrollDelta::Lines(gpui::point(0., -1_000_000.)),
        ..gpui::ScrollEvent::default()
    });
    cx.run_until_parked();
}

/// #660: a bin of 20,000 items, big folders among them, read slowly. The first items show as
/// soon as they are read, without waiting for the rest; Restore all and Empty wait for the whole
/// bin; window activation meanwhile doesn't start the listing over (it used to, so a slow bin
/// never showed); and the listing ends with every item, newest first, and no "Loading" left.
#[gpui::test]
fn a_big_bin_shows_its_first_items_while_the_rest_is_read(cx: &mut TestAppContext) {
    const TOTAL: usize = 20_000;
    const CHUNK: usize = 500;
    const FOLDER: u64 = 5 << 30;
    let shell = Arc::new(FakeShell::default());
    let (gate_tx, gate) = flume::unbounded();
    *shell.recycle_gate.lock() = Some(gate);
    shell.recycle_chunk.store(CHUNK, Ordering::Relaxed);
    *shell.recycled.lock() = (0..TOTAL)
        .map(|ix| {
            let folder = ix % 10 == 0;
            crate::shell::RecycledItem {
                now: format!(r"C:\$Recycle.Bin\S-1\$R{ix:06}"),
                name: if folder {
                    format!("folder {ix}")
                } else {
                    format!("file {ix}.txt")
                },
                from: PathBuf::from(r"C:\o"),
                deleted: Some(std::time::UNIX_EPOCH + Duration::from_secs(ix as u64)),
                size: if folder { FOLDER } else { 1 },
                is_dir: folder,
            }
        })
        .collect();
    let (page, cx) = open_bin_page(cx, &shell);

    // The first batch shows while the rest waits on the slow bin.
    wait_screen(cx, "the first batch", |cx| bin_count(cx) == CHUNK as u64);
    assert_eq!(bin_message(cx), None, "the items show, not Loading");
    assert_eq!(
        bin_status(cx),
        tn!("recycle.listing", CHUNK).into_owned(),
        "the rest is still read"
    );
    assert!(!offers_whole_bin(cx), "Restore all and Empty wait");

    // Window activation goes on with the listing running, rather than starting over.
    for _ in 0..3 {
        page.update(cx, crate::recycle_bin::RecycleBin::refresh);
        cx.run_until_parked();
    }
    assert_eq!(shell.recycle_listings.load(Ordering::Relaxed), 1);

    for _ in 1..TOTAL / CHUNK {
        gate_tx.send(()).unwrap();
    }
    // The listing ends: the status gives the whole bin's count and size.
    let folders = (TOTAL / 10) as u64;
    let size = folders * FOLDER + (TOTAL as u64 - folders);
    let summary = tn!(
        "recycle.summary",
        TOTAL,
        size = arke_core::format::format_size(size)
    )
    .into_owned();
    wait_screen(cx, "the whole bin", |cx| bin_status(cx) == summary);
    assert_eq!(bin_count(cx), TOTAL as u64);
    assert_eq!(
        bin_rows(cx).first().map(String::as_str),
        Some("file 19999.txt"),
        "newest first"
    );
    scroll_bin_to_end(cx);
    assert_eq!(bin_rows(cx).last().map(String::as_str), Some("folder 0"));
    assert_eq!(bin_message(cx), None);
    assert!(offers_whole_bin(cx));
    assert_eq!(shell.recycle_listings.load(Ordering::Relaxed), 1);
}

/// #660: a bin that can't be listed says why instead of staying on "Loading": with nothing read,
/// the reason shows in place of the list; with a part read, those items show and the reason is in
/// a toast, and Restore all and Empty wait for a whole listing.
#[gpui::test]
fn a_bin_that_cant_be_listed_says_why_instead_of_loading(cx: &mut TestAppContext) {
    let shell = Arc::new(FakeShell::default());
    *shell.recycle_error.lock() = Some("The bin can't be read".to_owned());
    let (page, cx) = open_bin_page(cx, &shell);
    // The reason shows in place of the list, not "Loading".
    wait_screen(cx, "the listing ends", |cx| {
        bin_message(cx).as_deref() == Some("The bin can't be read")
    });

    // Part of it read.
    let item = |name: &str, secs: u64| crate::shell::RecycledItem {
        now: format!(r"C:\$Recycle.Bin\S-1\$R{name}"),
        name: name.to_owned(),
        from: PathBuf::from(r"C:\o"),
        deleted: Some(std::time::UNIX_EPOCH + Duration::from_secs(secs)),
        size: 1,
        is_dir: false,
    };
    *shell.recycled.lock() = vec![item("a.txt", 100), item("b.txt", 200)];
    page.update(cx, crate::recycle_bin::RecycleBin::reload);
    // The listing ends with the reason in a toast.
    wait_screen(cx, "partly listed", |cx| {
        bin_alerts(cx) == ["The bin can't be read"]
    });
    assert_eq!(bin_rows(cx), ["b.txt", "a.txt"]);
    assert_eq!(
        bin_message(cx),
        None,
        "the items show, not Loading or the reason"
    );
    assert!(!offers_whole_bin(cx), "only part of the bin is listed");

    // Readable again: the whole bin.
    *shell.recycle_error.lock() = None;
    page.update(cx, crate::recycle_bin::RecycleBin::reload);
    wait_screen(cx, "listed whole", offers_whole_bin);
    assert_eq!(bin_rows(cx), ["b.txt", "a.txt"]);
}

/// What a screen reader reads as focused now, as (role, label).
fn bin_reads(cx: &mut VisualTestContext) -> (String, String) {
    let screen = Screen::read(cx);
    let on = screen.focused().expect("something has the focus");
    (on.role().to_owned(), on.label().to_owned())
}

/// The bin's menu from the keyboard (#795): the menu key, Shift+F10 and Shift with the menu key
/// open the menu of the item the cursor is on, which takes the keyboard; Esc gives it back to the
/// list. The arrows walk the menu's rows, read as focused, and Enter runs one as its click does.
/// Enter on a row opens that menu too: the bin has no default command, and Enter doing nothing
/// left a screen reader user stuck (#795).
#[gpui::test]
fn the_bin_menu_works_from_the_keyboard(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\o", vec![file("a.txt", 1)]);
    let shell = Arc::new(FakeShell::default());
    let item = |name: &str, secs: u64| crate::shell::RecycledItem {
        now: format!(r"C:\$Recycle.Bin\S-1\$R{name}"),
        name: name.to_owned(),
        from: PathBuf::from(r"C:\o"),
        deleted: Some(std::time::UNIX_EPOCH + Duration::from_secs(secs)),
        size: 1,
        is_dir: false,
    };
    *shell.recycled.lock() = vec![item("old.txt", 100), item("new.txt", 300)];
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::clone(&shell), r"C:\o");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\o"));
    read_bin(cx);
    open_recycle(cx);
    wait_screen(cx, "listed", |cx| bin_rows(cx) == ["new.txt", "old.txt"]);
    let (restore, origin, purge) = (
        t!("recycle.restore").into_owned(),
        t!("recycle.open_from").into_owned(),
        t!("recycle.purge").into_owned(),
    );

    cx.simulate_keystrokes("down");
    assert_eq!(bin_selected(cx), ["new.txt"]);
    assert!(bin_focused(cx));
    for keys in ["menu", "shift-f10", "shift-menu"] {
        cx.simulate_keystrokes(keys);
        let (role, _) = bin_reads(cx);
        assert_eq!(role, "Menu", "{keys} opens the menu, which has the keys");
        let rows = Screen::read(cx).labels("MenuItem");
        for row in [&restore, &origin, &purge] {
            assert!(rows.contains(row), "{keys}: {row} in {rows:?}");
        }
        cx.simulate_keystrokes("escape");
        let (role, name) = bin_reads(cx);
        assert_eq!(
            role, "ListBoxOption",
            "{keys}: Esc gives the keys back to the list"
        );
        assert!(name.starts_with("new.txt"), "{keys}: on the item: {name}");
        assert_eq!(bin_selected(cx), ["new.txt"], "{keys}");
    }

    // Enter on the row opens its menu, and runs nothing by itself.
    cx.simulate_keystrokes("enter");
    let (role, _) = bin_reads(cx);
    assert_eq!(
        role, "Menu",
        "Enter opens the item's menu, which has the keys"
    );
    assert!(!asking(cx));
    assert!(shell.undone.lock().is_empty());
    cx.simulate_keystrokes("escape");
    assert_eq!(bin_reads(cx).0, "ListBoxOption", "Esc gives the keys back");
    assert_eq!(bin_rows(cx), ["new.txt", "old.txt"]);

    // The arrows walk the rows, round the ends.
    cx.simulate_keystrokes("shift-f10");
    bin_reads(cx);
    cx.simulate_keystrokes("down");
    assert_eq!(bin_reads(cx), ("MenuItem".to_owned(), restore.clone()));
    cx.simulate_keystrokes("down");
    assert_eq!(bin_reads(cx), ("MenuItem".to_owned(), origin));
    cx.simulate_keystrokes("end");
    assert_eq!(bin_reads(cx), ("MenuItem".to_owned(), purge.clone()));
    cx.simulate_keystrokes("down");
    assert_eq!(bin_reads(cx), ("MenuItem".to_owned(), restore));
    cx.simulate_keystrokes("up");
    assert_eq!(bin_reads(cx), ("MenuItem".to_owned(), purge));

    // Enter on Delete permanently asks first, as its click does.
    cx.simulate_keystrokes("enter");
    assert!(asking(cx), "Delete permanently asks");
    answer(cx, false);
    assert!(shell.purged.lock().is_empty());

    // Enter on Restore restores.
    cx.simulate_keystrokes("shift-f10");
    bin_reads(cx);
    cx.simulate_keystrokes("down enter");
    wait_screen(cx, "restored", |cx| bin_rows(cx) == ["old.txt"]);
    assert_eq!(shell.undone.lock().len(), 1);
}

/// Opened from another program (shell:RecycleBinFolder, a new tab of the window used last), the
/// Recycle Bin page has the keyboard once its items are in, and keeps it while the tab's folder
/// underneath is listed: Down then reaches its first item.
#[gpui::test]
fn the_bin_opened_from_outside_has_the_keyboard(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\o", vec![file("a.txt", 1)]);
    let shell = Arc::new(FakeShell::default());
    *shell.recycled.lock() = vec![crate::shell::RecycledItem {
        now: r"C:\$Recycle.Bin\S-1\$Rold.txt".to_owned(),
        name: "old.txt".to_owned(),
        from: PathBuf::from(r"C:\o"),
        deleted: Some(std::time::UNIX_EPOCH + Duration::from_secs(100)),
        size: 1,
        is_dir: false,
    }];
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::clone(&shell), r"C:\o");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\o"));
    read_bin(cx);
    ws.update_in(cx, |ws, window, cx| {
        ws.open_external(
            arke_core::takeover::Target::RecycleBin,
            Vec::new(),
            window,
            cx,
        );
    });
    wait_screen(cx, "listed", |cx| bin_rows(cx) == ["old.txt"]);
    for _ in 0..20 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(bin_focused(cx), "{:?}", bin_reads(cx));
    cx.simulate_keystrokes("down");
    assert_eq!(bin_selected(cx), ["old.txt"]);
}

/// #795: a delete that fails while the keyboard is on the items puts it on the error message's
/// Close, where a screen reader reads the message; Escape goes back to the items and leaves the
/// message, and Enter on Close closes it and gives the keyboard back to the items.
#[gpui::test]
fn the_bin_error_message_takes_the_keyboard(cx: &mut TestAppContext) {
    let shell = Arc::new(FakeShell::default());
    shell.fail_delete.lock().push((
        PathBuf::from(r"C:\o\held.docx"),
        FailReason::InUse,
        Vec::new(),
    ));
    let (_, cx) = open_recycle_page(cx, &shell, &["a.txt", "held.docx"]);
    click_row(cx, "held.docx");
    assert!(bin_focused(cx));
    cx.simulate_keystrokes("delete");
    answer(cx, true);
    wait_screen(cx, "the failure", |cx| !bin_alerts(cx).is_empty());
    cx.run_until_parked();
    let close = t!("toast.close").into_owned();
    assert_eq!(bin_reads(cx), ("Button".to_owned(), close.clone()));

    cx.simulate_keystrokes("escape");
    assert!(
        bin_focused(cx),
        "Esc: back to the items: {:?}",
        bin_reads(cx)
    );
    assert!(!bin_alerts(cx).is_empty(), "the message stays");

    // The next failure takes it again; Enter on Close closes the message.
    click_row(cx, "held.docx");
    cx.simulate_keystrokes("delete");
    answer(cx, true);
    cx.run_until_parked();
    wait_screen(cx, "on Close", |cx| {
        bin_reads(cx) == ("Button".to_owned(), close.clone())
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(bin_alerts(cx), Vec::<String>::new());
    assert!(bin_focused(cx), "{:?}", bin_reads(cx));
}
