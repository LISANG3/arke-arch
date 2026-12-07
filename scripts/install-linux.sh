#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_SRC="${REPO_ROOT}/target/release/arke"
BIN_DST="${HOME}/.local/bin/arke"
DATA_HOME="${XDG_DATA_HOME:-${HOME}/.local/share}"
CONFIG_HOME="${XDG_CONFIG_HOME:-${HOME}/.config}"

if [[ ! -x "${BIN_SRC}" ]]; then
    echo "Release binary not found at ${BIN_SRC}" >&2
    echo "Build it first with: cargo build --offline --release --bin arke" >&2
    exit 1
fi

# Stop running services/resident instance cleanly before replacing the binary
systemctl --user stop plasma-dolphin.service arke-portal.service arke-filemanager.service 2>/dev/null || true
if [[ -x "${BIN_DST}" ]]; then
    "${BIN_DST}" --quit 2>/dev/null || true
fi

install -Dm755 "${BIN_SRC}" "${BIN_DST}"

# Icons
install -Dm644 "${REPO_ROOT}/crates/app/assets/brand/arke.svg" \
    "${DATA_HOME}/icons/hicolor/scalable/apps/arke.svg"
install -Dm644 "${REPO_ROOT}/crates/app/assets/brand/arke-32.png" \
    "${DATA_HOME}/icons/hicolor/32x32/apps/arke.png"
install -Dm644 "${REPO_ROOT}/crates/app/assets/brand/arke-96.png" \
    "${DATA_HOME}/icons/hicolor/96x96/apps/arke.png"

# Desktop entry
mkdir -p "${DATA_HOME}/applications"
cat > "${DATA_HOME}/applications/arke.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Arke
GenericName=File Manager
Comment=Fast GPU-rendered file manager
Exec=${BIN_DST} %U
Icon=arke
Terminal=false
Categories=System;FileTools;FileManager;Utility;
MimeType=inode/directory;
StartupWMClass=arke
EOF

# systemd user units (ensures graphical-session env like WAYLAND_DISPLAY is inherited cleanly)
mkdir -p "${CONFIG_HOME}/systemd/user"
cat > "${CONFIG_HOME}/systemd/user/arke-portal.service" <<EOF
[Unit]
Description=Arke XDG Desktop Portal FileChooser backend
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Type=dbus
BusName=org.freedesktop.impl.portal.desktop.arke
ExecStart=${BIN_DST} --portal-daemon
Slice=session.slice
EOF

cat > "${CONFIG_HOME}/systemd/user/arke-filemanager.service" <<EOF
[Unit]
Description=Arke FileManager1 D-Bus service
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Type=dbus
BusName=org.freedesktop.FileManager1
ExecStart=${BIN_DST} --background
Slice=app-graphical.slice
EOF

# Session D-Bus activation for org.freedesktop.FileManager1 ("Show in folder")
mkdir -p "${DATA_HOME}/dbus-1/services"
cat > "${DATA_HOME}/dbus-1/services/org.freedesktop.FileManager1.service" <<EOF
[D-BUS Service]
Name=org.freedesktop.FileManager1
Exec=${BIN_DST} --background
SystemdService=arke-filemanager.service
EOF

# Session D-Bus activation for Arke XDG Desktop Portal FileChooser backend
cat > "${DATA_HOME}/dbus-1/services/org.freedesktop.impl.portal.desktop.arke.service" <<EOF
[D-BUS Service]
Name=org.freedesktop.impl.portal.desktop.arke
Exec=${BIN_DST} --portal-daemon
SystemdService=arke-portal.service
EOF

# Hyprland portal preferences (keeps Hyprland screencast/screenshot & GTK fallback)
mkdir -p "${CONFIG_HOME}/xdg-desktop-portal"
cat > "${CONFIG_HOME}/xdg-desktop-portal/hyprland-portals.conf" <<'EOF'
[preferred]
default=hyprland;gtk
org.freedesktop.impl.portal.FileChooser=arke;gtk
EOF

# Default file manager for inode/directory
xdg-mime default arke.desktop inode/directory

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${DATA_HOME}/applications" || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "${DATA_HOME}/icons/hicolor" 2>/dev/null || true
fi

# Reload systemd & dbus-broker so newly created ~/.local/share/dbus-1/services are immediately activatable
if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload 2>/dev/null || true
    systemctl --user reload dbus-broker 2>/dev/null \
        || busctl --user call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig 2>/dev/null \
        || true
    systemctl --user restart xdg-desktop-portal 2>/dev/null || true
fi

echo "Installed Arke to ${BIN_DST}"
echo "Default inode/directory handler: $(xdg-mime query default inode/directory)"
if [[ ! -f /usr/share/xdg-desktop-portal/portals/arke.portal ]]; then
    echo ""
    echo "To activate Arke as the system FileChooser portal, run once with root:"
    echo "  sudo install -Dm644 ${REPO_ROOT}/packaging/linux/arke.portal /usr/share/xdg-desktop-portal/portals/arke.portal"
    echo "  systemctl --user restart xdg-desktop-portal"
fi
