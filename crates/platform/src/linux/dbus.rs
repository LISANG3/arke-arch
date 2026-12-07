//! Shared session D-Bus connection for Linux platform services (`tray`, `takeover`, `open`).
//!
//! `zbus` with `async-io` spawns an internal `"zbus::Connection executor"` thread per connection.
//! Sharing a single session connection across SNI tray, `org.freedesktop.FileManager1`, and
//! one-shot D-Bus calls avoids duplicate sockets, object servers, and background threads.

use parking_lot::Mutex;

static SESSION: Mutex<Option<zbus::Connection>> = Mutex::new(None);

/// Returns the shared session D-Bus connection, connecting lazily on first use.
pub(crate) async fn session() -> zbus::Result<zbus::Connection> {
    if let Some(conn) = SESSION.lock().as_ref() {
        return Ok(conn.clone());
    }
    let conn = zbus::Connection::session().await?;
    let mut guard = SESSION.lock();
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.clone());
    }
    *guard = Some(conn.clone());
    drop(guard);
    Ok(conn)
}
