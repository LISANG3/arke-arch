//! Linux system tray via StatusNotifierItem (`org.kde.StatusNotifierItem`) and
//! `com.canonical.dbusmenu` over D-Bus (`zbus`). Compatible with Waybar (Hyprland), KDE Plasma,
//! GNOME AppIndicator, SwayNC and AGS.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use parking_lot::Mutex;
use zbus::zvariant::{OwnedValue, Value};

use crate::tray::TrayCommand;

/// Localized menu item labels supplied by the app.
#[derive(Clone, Debug)]
pub struct Labels {
    /// "Open Arke"
    pub open: String,
    /// "Open folders in Arke"
    pub takeover: String,
    /// "Quit"
    pub quit: String,
    /// Optional update item label.
    pub update: Option<String>,
}

type LabelsFn = fn(Option<&str>) -> Labels;

struct TrayState {
    tx: flume::Sender<TrayCommand>,
    labels_fn: LabelsFn,
    visible: AtomicBool,
    takeover: AtomicBool,
    update: Mutex<Option<String>>,
    revision: AtomicU32,
}

static STATE: Mutex<Option<Arc<TrayState>>> = Mutex::new(None);
static RUNNING: AtomicBool = AtomicBool::new(false);

const MENU_OPEN: i32 = 1;
const MENU_TAKEOVER: i32 = 2;
const MENU_UPDATE: i32 = 3;
const MENU_QUIT: i32 = 4;

struct SniItem {
    state: Arc<TrayState>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl SniItem {
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &'static str {
        "arke"
    }

    #[zbus(property)]
    fn title(&self) -> &'static str {
        "Arke"
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        if self.state.visible.load(Ordering::Relaxed) {
            "Active"
        } else {
            "Passive"
        }
    }

    #[zbus(property)]
    fn icon_name(&self) -> &'static str {
        "system-file-manager"
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn menu(&self) -> zbus::zvariant::ObjectPath<'static> {
        zbus::zvariant::ObjectPath::from_static_str_unchecked("/MenuBar")
    }

    fn activate(&self, _x: i32, _y: i32) {
        let _ = self.state.tx.send(TrayCommand::Open);
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {
        let _ = self.state.tx.send(TrayCommand::Open);
    }
}

struct DbusMenu {
    state: Arc<TrayState>,
}

type MenuItemTuple = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

fn prop_str(s: &str) -> OwnedValue {
    Value::from(s)
        .try_into()
        .unwrap_or_else(|_| OwnedValue::from(0i32))
}

fn prop_i32(v: i32) -> OwnedValue {
    OwnedValue::from(v)
}

fn prop_bool(v: bool) -> OwnedValue {
    OwnedValue::from(v)
}

fn make_item(id: i32, props: HashMap<String, OwnedValue>) -> OwnedValue {
    let tuple: MenuItemTuple = (id, props, Vec::new());
    Value::from(tuple)
        .try_into()
        .unwrap_or_else(|_| OwnedValue::from(0i32))
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl DbusMenu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "normal"
    }

    fn get_layout(
        &self,
        parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> (u32, MenuItemTuple) {
        let rev = self.state.revision.load(Ordering::Relaxed);
        if parent_id != 0 {
            return (rev, (parent_id, HashMap::new(), Vec::new()));
        }
        let update_ver = self.state.update.lock().clone();
        let labels = (self.state.labels_fn)(update_ver.as_deref());
        let mut children = Vec::new();

        let mut p_open = HashMap::new();
        p_open.insert("label".to_owned(), prop_str(&labels.open));
        p_open.insert("enabled".to_owned(), prop_bool(true));
        children.push(make_item(MENU_OPEN, p_open));

        let mut p_take = HashMap::new();
        p_take.insert("label".to_owned(), prop_str(&labels.takeover));
        p_take.insert("toggle-type".to_owned(), prop_str("checkmark"));
        p_take.insert(
            "toggle-state".to_owned(),
            prop_i32(i32::from(self.state.takeover.load(Ordering::Relaxed))),
        );
        p_take.insert("enabled".to_owned(), prop_bool(true));
        children.push(make_item(MENU_TAKEOVER, p_take));

        if let Some(upd) = &labels.update {
            let mut p_upd = HashMap::new();
            p_upd.insert("label".to_owned(), prop_str(upd));
            p_upd.insert("enabled".to_owned(), prop_bool(true));
            children.push(make_item(MENU_UPDATE, p_upd));
        }

        let mut p_sep = HashMap::new();
        p_sep.insert("type".to_owned(), prop_str("separator"));
        children.push(make_item(99, p_sep));

        let mut p_quit = HashMap::new();
        p_quit.insert("label".to_owned(), prop_str(&labels.quit));
        p_quit.insert("enabled".to_owned(), prop_bool(true));
        children.push(make_item(MENU_QUIT, p_quit));

        let mut root_props = HashMap::new();
        root_props.insert("children-display".to_owned(), prop_str("submenu"));
        (rev, (0, root_props, children))
    }

    fn event(&self, id: i32, event_id: &str, _data: Value<'_>, _timestamp: u32) {
        if event_id != "clicked" {
            return;
        }
        let cmd = match id {
            MENU_OPEN => TrayCommand::Open,
            MENU_TAKEOVER => TrayCommand::ToggleTakeover,
            MENU_UPDATE => TrayCommand::Update,
            MENU_QUIT => TrayCommand::Quit,
            _ => return,
        };
        let _ = self.state.tx.send(cmd);
    }

    fn about_to_show(&self, _id: i32) -> bool {
        true
    }
}

/// Installs the SNI tray command receiver and starts the background D-Bus service.
#[must_use]
pub fn install(labels: LabelsFn) -> Option<flume::Receiver<TrayCommand>> {
    let (tx, rx) = flume::unbounded();
    let state = Arc::new(TrayState {
        tx,
        labels_fn: labels,
        visible: AtomicBool::new(false),
        takeover: AtomicBool::new(false),
        update: Mutex::new(None),
        revision: AtomicU32::new(1),
    });
    *STATE.lock() = Some(Arc::clone(&state));
    if !RUNNING.swap(true, Ordering::AcqRel) {
        crate::spawn_thread("arke-sni-tray", move || {
            run_sni_service(state);
        });
    }
    Some(rx)
}

fn run_sni_service(state: Arc<TrayState>) {
    let res: zbus::Result<()> = futures_lite::future::block_on(async move {
        let pid = std::process::id();
        let bus_name = format!("org.kde.StatusNotifierItem-{pid}-1");
        let conn = crate::linux::dbus::session().await?;
        let server = conn.object_server();
        server
            .at("/StatusNotifierItem", SniItem { state: Arc::clone(&state) })
            .await?;
        server.at("/MenuBar", DbusMenu { state }).await?;
        conn.request_name(bus_name.as_str()).await?;

        let watcher = zbus::Proxy::new(
            &conn,
            "org.kde.StatusNotifierWatcher",
            "/StatusNotifierWatcher",
            "org.kde.StatusNotifierWatcher",
        )
        .await?;
        let _ = watcher
            .call_noreply("RegisterStatusNotifierItem", &(bus_name.as_str(),))
            .await;

        // The shared session connection's executor serves both exported objects; this setup
        // thread exits immediately instead of parking permanently.
        Ok(())
    });
    if let Err(err) = res {
        log::debug!("Linux SNI tray unavailable: {err}");
    }
}

/// Shows or hides the SNI tray icon.
pub fn set_visible(visible: bool) -> bool {
    if let Some(state) = STATE.lock().as_ref() {
        state.visible.store(visible, Ordering::Relaxed);
        state.revision.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    false
}

/// Updates the "Open folders in Arke" checkmark in the tray menu.
pub fn set_takeover(on: bool) {
    if let Some(state) = STATE.lock().as_ref() {
        state.takeover.store(on, Ordering::Relaxed);
        state.revision.fetch_add(1, Ordering::Relaxed);
    }
}

/// Updates the optional "Update available" menu entry.
pub fn set_update(version: Option<String>) {
    if let Some(state) = STATE.lock().as_ref() {
        *state.update.lock() = version;
        state.revision.fetch_add(1, Ordering::Relaxed);
    }
}

/// Hides the tray icon before Arke exits.
pub fn remove() {
    let _ = set_visible(false);
}
