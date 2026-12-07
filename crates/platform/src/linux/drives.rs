//! Linux drives, mounts, XDG user directories, volume info, eject and mount hotplug watcher.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::DriveEvent;
use crate::error::EjectError;
use crate::types::VolumeInfo;

/// Pseudo and virtual filesystem types that are never user-facing drives.
const PSEUDO_FS: &[&str] = &[
    "autofs",
    "binfmt_misc",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devpts",
    "devtmpfs",
    "efivarfs",
    "fuse.portal",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nsfs",
    "overlay",
    "proc",
    "pstore",
    "ramfs",
    "rpc_pipefs",
    "securityfs",
    "selinuxfs",
    "squashfs",
    "sysfs",
    "tmpfs",
    "tracefs",
];

/// Network filesystem types.
const NETWORK_FS: &[&str] = &[
    "cifs",
    "smb3",
    "smbfs",
    "nfs",
    "nfs4",
    "fuse.sshfs",
    "fuse.rclone",
    "fuse.gvfsd-fuse",
    "davfs",
    "9p",
    "virtiofs",
    "afs",
    "ceph",
    "glusterfs",
];

/// Optical filesystem types.
const OPTICAL_FS: &[&str] = &["iso9660", "udf"];

/// One parsed entry from `/proc/self/mountinfo`.
#[derive(Clone, Debug)]
pub struct MountEntry {
    /// Mount point path (unescaped).
    pub mount_point: PathBuf,
    /// Filesystem type (`ext4`, `btrfs`, `vfat`, `cifs`, ...).
    pub fs_type: String,
    /// Mount source (`/dev/nvme0n1p2`, `//server/share`, ...).
    pub source: String,
    /// Superblock root inside the device (used to hide bind mounts of subtrees).
    pub fs_root: String,
}

impl MountEntry {
    /// Whether this mount is backed by a network filesystem.
    #[must_use]
    pub fn is_network(&self) -> bool {
        NETWORK_FS.contains(&self.fs_type.as_str())
    }

    /// Whether this mount is a pseudo/virtual kernel filesystem.
    #[must_use]
    pub fn is_pseudo(&self) -> bool {
        PSEUDO_FS.contains(&self.fs_type.as_str())
    }

    /// Whether this mount is an optical disc filesystem or `/dev/sr*`.
    #[must_use]
    pub fn is_optical(&self) -> bool {
        OPTICAL_FS.contains(&self.fs_type.as_str()) || self.source.starts_with("/dev/sr")
    }

    /// Whether this mount is removable (USB, SD card, optical, or mounted under `/run/media` / `/media`).
    #[must_use]
    pub fn is_removable(&self) -> bool {
        if self.is_optical() {
            return true;
        }
        if self.mount_point.starts_with("/run/media") || self.mount_point.starts_with("/media") {
            return true;
        }
        base_block_device(&self.source).is_some_and(|dev| {
            read_sysfs_u32(&format!("/sys/block/{dev}/removable")) == Some(1)
        })
    }

    /// Whether this mount is a bind mount of a subdirectory on a local filesystem (not a Btrfs
    /// subvolume or network share), rather than a partition/volume root.
    #[must_use]
    pub fn is_subpath_bind(&self) -> bool {
        !self.is_network() && self.fs_type != "btrfs" && self.fs_root != "/"
    }

    /// Whether this mount should appear under "This PC" / drives in the sidebar and Home.
    #[must_use]
    pub fn is_user_visible(&self) -> bool {
        if self.is_pseudo() {
            return false;
        }
        let mp = self.mount_point.as_os_str().as_bytes();
        // Skip system/boot/container internal mounts.
        if mp.starts_with(b"/boot")
            || mp.starts_with(b"/efi")
            || mp.starts_with(b"/proc")
            || mp.starts_with(b"/sys")
            || mp.starts_with(b"/dev")
            || mp.starts_with(b"/var/lib/")
            || mp.starts_with(b"/snap/")
            || (mp.starts_with(b"/run/") && !mp.starts_with(b"/run/media/"))
        {
            return false;
        }
        if self.mount_point == Path::new("/") {
            return true;
        }
        // Hide bind mounts of subdirectories (e.g. `/mnt/windows_d/tools -> /mnt/tools`), which
        // share the same underlying block device and are not separate drives.
        if self.is_subpath_bind() {
            return false;
        }
        // Keep real block devices, network mounts, and `/run/media` / `/media` / `/mnt` mounts.
        if self.is_network()
            || self.mount_point.starts_with("/run/media/")
            || self.mount_point.starts_with("/media/")
            || self.mount_point.starts_with("/mnt/")
            || self.mount_point == Path::new("/home")
        {
            return true;
        }
        // Other block-backed mounts.
        self.source.starts_with("/dev/")
    }
}

/// Unescapes octal sequences (`\040` -> `' '`, etc.) in `/proc/self/mountinfo`.
fn unescape_mount_field(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4].iter().all(|b| (b'0'..=b'7').contains(b))
        {
            let val = (bytes[i + 1] - b'0') * 64 + (bytes[i + 2] - b'0') * 8 + (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses `/proc/self/mountinfo`.
#[must_use]
pub fn read_mounts() -> Vec<MountEntry> {
    let Ok(text) = fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let lfields: Vec<&str> = left.split_whitespace().collect();
        let rfields: Vec<&str> = right.split_whitespace().collect();
        if lfields.len() < 5 || rfields.len() < 2 {
            continue;
        }
        let fs_root = unescape_mount_field(lfields[3]);
        let mount_point = PathBuf::from(unescape_mount_field(lfields[4]));
        let fs_type = unescape_mount_field(rfields[0]);
        let source = unescape_mount_field(rfields[1]);
        out.push(MountEntry {
            mount_point,
            fs_type,
            source,
            fs_root,
        });
    }
    out
}

/// Finds the mount entry with the longest prefix matching `path`.
#[must_use]
pub fn mount_for(path: &Path) -> Option<MountEntry> {
    let mounts = read_mounts();
    let mut best: Option<MountEntry> = None;
    let mut best_len = 0usize;
    for m in mounts {
        if path.starts_with(&m.mount_point) {
            let len = m.mount_point.as_os_str().len();
            if best.is_none() || len >= best_len {
                best_len = len;
                best = Some(m);
            }
        }
    }
    best
}

/// Space `(free_available_to_user, total)` in bytes via `statvfs`.
#[must_use]
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st = MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `cpath` is NUL-terminated and `st` is valid writable storage.
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), st.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `statvfs` returned 0, so `st` is initialized.
    let st = unsafe { st.assume_init() };
    let frsize = if st.f_frsize > 0 { st.f_frsize } else { st.f_bsize };
    let free = st.f_bavail.saturating_mul(frsize);
    let total = st.f_blocks.saturating_mul(frsize);
    Some((free, total))
}

/// Requeries `(free, total)` bytes for each mount root.
#[must_use]
pub fn disk_spaces(roots: &[PathBuf]) -> Vec<(PathBuf, (u64, u64))> {
    roots
        .iter()
        .filter_map(|r| Some((r.clone(), disk_space(r)?)))
        .collect()
}

/// Reads `/dev/disk/by-label` symlinks mapping canonical block device path -> label.
#[must_use]
pub fn block_labels() -> HashMap<PathBuf, String> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir("/dev/disk/by-label") else {
        return map;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(target) = fs::canonicalize(entry.path()) {
            let decoded = decode_udev_label(&name);
            map.insert(target, decoded);
        }
    }
    map
}

fn decode_udev_label(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1] == b'x'
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 2..i + 4])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 4;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Display label for a mount entry (disk label, folder name, or `/` for root).
#[must_use]
pub fn mount_label(m: &MountEntry, labels: &HashMap<PathBuf, String>) -> String {
    if let Ok(canon) = fs::canonicalize(&m.source)
        && let Some(label) = labels.get(&canon)
        && !label.is_empty()
    {
        return label.clone();
    }
    if m.mount_point == Path::new("/") {
        return "/".to_owned();
    }
    m.mount_point.file_name().map_or_else(
        || m.mount_point.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Returns `VolumeInfo` (label, filesystem name, block size) for `root`.
#[must_use]
pub fn volume_info(root: &Path) -> Option<VolumeInfo> {
    let m = mount_for(root)?;
    let labels = block_labels();
    let label = mount_label(&m, &labels);
    let cluster = statvfs_bsize(root).unwrap_or(4096);
    Some(VolumeInfo {
        label,
        file_system: m.fs_type,
        cluster,
    })
}

fn statvfs_bsize(path: &Path) -> Option<u64> {
    let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st = MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `cpath` is NUL-terminated and `st` is valid writable storage.
    if unsafe { libc::statvfs(cpath.as_ptr(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: `statvfs` succeeded.
    let st = unsafe { st.assume_init() };
    Some(if st.f_bsize > 0 { st.f_bsize } else { st.f_frsize })
}

/// Resolves the base block device name (e.g. `nvme0n1`, `sda`) for `/sys/block/<name>`.
fn base_block_device(source: &str) -> Option<String> {
    let canon = fs::canonicalize(source).unwrap_or_else(|_| PathBuf::from(source));
    let name = canon.file_name()?.to_str()?;
    // Handle `nvme0n1p2`, `mmcblk0p1`, `loop0p1` -> strip `p<digits>`.
    if (name.starts_with("nvme") || name.starts_with("mmcblk") || name.starts_with("loop"))
        && let Some((base, part)) = name.rsplit_once('p')
        && !part.is_empty()
        && part.bytes().all(|b| b.is_ascii_digit())
    {
        return Some(base.to_owned());
    }
    // Handle `sda1`, `vda2`, `hda1` -> strip trailing digits.
    let stripped = name.trim_end_matches(|c: char| c.is_ascii_digit());
    if !stripped.is_empty() && Path::new("/sys/block").join(stripped).exists() {
        return Some(stripped.to_owned());
    }
    if Path::new("/sys/block").join(name).exists() {
        return Some(name.to_owned());
    }
    None
}

fn read_sysfs_u32(path: &str) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Whether the drive holding `path` is a spinning HDD (`rotational == 1`).
#[must_use]
pub fn drive_seeks(path: &Path) -> bool {
    let Some(m) = mount_for(path) else {
        return false;
    };
    base_block_device(&m.source)
        .and_then(|dev| read_sysfs_u32(&format!("/sys/block/{dev}/queue/rotational")))
        == Some(1)
}

/// Whether `path` sits on a local solid-state drive.
#[must_use]
pub fn solid_state(path: &Path) -> bool {
    let Some(m) = mount_for(path) else {
        return false;
    };
    if m.is_network() || m.is_optical() {
        return false;
    }
    base_block_device(&m.source)
        .and_then(|dev| read_sysfs_u32(&format!("/sys/block/{dev}/queue/rotational")))
        == Some(0)
}

/// Whether `path` is on a network mount.
#[must_use]
pub fn is_network_path(path: &Path) -> bool {
    mount_for(path).is_some_and(|m| m.is_network())
}

/// Whether `path` is on a local disk (not network or optical).
#[must_use]
pub fn is_local_disk(path: &Path) -> bool {
    if arke_core::remote::is_remote(path) {
        return false;
    }
    mount_for(path).is_some_and(|m| !m.is_network() && !m.is_optical())
}

/// Whether `path` is on an internal fixed local disk (not removable, network, or optical).
#[must_use]
pub fn is_fixed_disk(path: &Path) -> bool {
    if arke_core::remote::is_remote(path) {
        return false;
    }
    mount_for(path).is_some_and(|m| !m.is_network() && !m.is_optical() && !m.is_removable())
}

/// Whether `root` can be ejected/unmounted by the user.
#[must_use]
pub fn is_ejectable(root: &Path) -> bool {
    mount_for(root).is_some_and(|m| m.mount_point == root && (m.is_removable() || m.is_network()))
}

/// Whether `root` is an optical disc drive.
#[must_use]
pub fn is_optical(root: &Path) -> bool {
    mount_for(root).is_some_and(|m| m.mount_point == root && m.is_optical())
}

/// Local fixed roots for global search indexing.
///
/// On Linux, indexing `$HOME` plus user-mounted fixed local partitions avoids traversing
/// `/proc`, `/sys`, `/usr`, etc., and stays well within inotify watch limits.
#[must_use]
pub fn fixed_drive_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = crate::paths::home_dir() {
        roots.push(home);
    }
    let home_dev = roots
        .first()
        .and_then(|h| fs::metadata(h).ok())
        .map(|m| m.dev());
    for m in read_mounts() {
        if !m.is_user_visible() || m.is_network() || m.is_removable() || m.is_optical() {
            continue;
        }
        if m.mount_point == Path::new("/") || m.mount_point == Path::new("/home") {
            continue;
        }
        if let Ok(meta) = fs::metadata(&m.mount_point)
            && home_dev != Some(meta.dev())
            && !roots.contains(&m.mount_point)
        {
            roots.push(m.mount_point);
        }
    }
    roots
}

/// Network mount points.
#[must_use]
pub fn network_drive_roots() -> Vec<PathBuf> {
    read_mounts()
        .into_iter()
        .filter(|m| m.is_network())
        .map(|m| m.mount_point)
        .collect()
}

/// Safe eject/unmount via `udisksctl` (UDisks2), releasing open watchers on the volume first.
pub fn eject_drive(root: &Path) -> Result<(), EjectError> {
    let Some(m) = mount_for(root) else {
        return Err(EjectError::NotFound);
    };
    if m.mount_point != root {
        return Err(EjectError::NotDrive);
    }
    arke_core::watches::release_volume(root);
    let unmount = Command::new("udisksctl")
        .args(["unmount", "--no-user-interaction", "-b", &m.source])
        .output();
    match unmount {
        Ok(out) if out.status.success() => {
            if m.is_removable() && !m.is_optical() {
                let _ = Command::new("udisksctl")
                    .args(["power-off", "--no-user-interaction", "-b", &m.source])
                    .output();
            }
            arke_core::watches::forget_volume(root);
            Ok(())
        }
        Ok(out) => {
            arke_core::watches::rearm_volume(root);
            let msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            if msg.to_ascii_lowercase().contains("busy") {
                Err(EjectError::Busy)
            } else {
                Err(EjectError::Shell(if msg.is_empty() {
                    "udisksctl unmount failed".to_owned()
                } else {
                    msg
                }))
            }
        }
        Err(err) => {
            arke_core::watches::rearm_volume(root);
            Err(EjectError::Shell(err.to_string()))
        }
    }
}

/// XDG standard user directories parsed from `~/.config/user-dirs.dirs`.
#[derive(Clone, Debug, Default)]
pub struct XdgUserDirs {
    /// Home directory (`$HOME`).
    pub home: Option<PathBuf>,
    /// `XDG_DESKTOP_DIR`.
    pub desktop: Option<PathBuf>,
    /// `XDG_DOWNLOAD_DIR`.
    pub downloads: Option<PathBuf>,
    /// `XDG_DOCUMENTS_DIR`.
    pub documents: Option<PathBuf>,
    /// `XDG_PICTURES_DIR`.
    pub pictures: Option<PathBuf>,
    /// `XDG_MUSIC_DIR`.
    pub music: Option<PathBuf>,
    /// `XDG_VIDEOS_DIR`.
    pub videos: Option<PathBuf>,
}

/// Reads standard XDG user directories, falling back to English defaults when they exist.
#[must_use]
pub fn xdg_user_dirs() -> XdgUserDirs {
    let home = crate::paths::home_dir();
    let mut dirs = XdgUserDirs {
        home: home.clone(),
        ..XdgUserDirs::default()
    };
    let Some(home) = home else {
        return dirs;
    };
    let config_root = crate::paths::roaming_root().unwrap_or_else(|| home.join(".config"));
    if let Ok(content) = fs::read_to_string(config_root.join("user-dirs.dirs")) {
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((key, raw_val)) = trimmed.split_once('=') else {
                continue;
            };
            let val = raw_val.trim().trim_matches('"');
            let resolved = if let Some(rest) = val.strip_prefix("$HOME/") {
                home.join(rest)
            } else if val == "$HOME" {
                home.clone()
            } else if val.starts_with('/') {
                PathBuf::from(val)
            } else {
                continue;
            };
            // Skip entries explicitly disabled by pointing at `$HOME`.
            if resolved == home {
                continue;
            }
            match key.trim() {
                "XDG_DESKTOP_DIR" => dirs.desktop = Some(resolved),
                "XDG_DOWNLOAD_DIR" => dirs.downloads = Some(resolved),
                "XDG_DOCUMENTS_DIR" => dirs.documents = Some(resolved),
                "XDG_PICTURES_DIR" => dirs.pictures = Some(resolved),
                "XDG_MUSIC_DIR" => dirs.music = Some(resolved),
                "XDG_VIDEOS_DIR" => dirs.videos = Some(resolved),
                _ => {}
            }
        }
    }
    let fallback = |slot: &mut Option<PathBuf>, name: &str| {
        if slot.is_none() {
            let p = home.join(name);
            if p.is_dir() {
                *slot = Some(p);
            }
        }
    };
    fallback(&mut dirs.desktop, "Desktop");
    fallback(&mut dirs.downloads, "Downloads");
    fallback(&mut dirs.documents, "Documents");
    fallback(&mut dirs.pictures, "Pictures");
    fallback(&mut dirs.music, "Music");
    fallback(&mut dirs.videos, "Videos");
    dirs
}

/// Opens a non-blocking `NETLINK_KOBJECT_UEVENT` socket for USB hotplug notifications.
fn open_usb_uevent_fd() -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    // SAFETY: creating a netlink kobject uevent datagram socket.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            libc::NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is a freshly created owned file descriptor.
    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    addr.nl_groups = 1; // kernel uevents
    let addr_ptr = (&raw const addr).cast::<libc::sockaddr>();
    let addr_len = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;
    // SAFETY: `owned` is valid and `addr_ptr` points to an initialized `sockaddr_nl`.
    if unsafe { libc::bind(owned.as_raw_fd(), addr_ptr, addr_len) } != 0 {
        return None;
    }
    Some(owned)
}

/// Drains pending netlink uevent packets, returning `true` if any USB add/remove/change arrived.
fn drain_usb_uevents(fd: libc::c_int) -> bool {
    let mut usb_changed = false;
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: `buf` is valid writable storage of length `buf.len()`.
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
        if n <= 0 {
            break;
        }
        let msg = &buf[..n as usize];
        let mut is_usb = false;
        let mut is_hotplug = false;
        for part in msg.split(|&b| b == 0) {
            if part == b"SUBSYSTEM=usb" {
                is_usb = true;
            } else if part == b"ACTION=add" || part == b"ACTION=remove" || part == b"ACTION=change"
            {
                is_hotplug = true;
            }
        }
        if is_usb && is_hotplug {
            usb_changed = true;
        }
    }
    usb_changed
}

/// Watches `/proc/self/mountinfo` via `poll(POLLPRI | POLLERR)` for instant mount/unmount events
/// and `NETLINK_KOBJECT_UEVENT` for USB portable device (MTP) hotplug.
#[must_use]
pub fn watch_drives() -> flume::Receiver<DriveEvent> {
    let (tx, rx) = flume::unbounded();
    crate::spawn_thread("arke-mount-watch", move || {
        let Ok(file) = fs::File::open("/proc/self/mountinfo") else {
            return;
        };
        let mount_fd = file.as_raw_fd();
        let uevent_fd = open_usb_uevent_fd();
        let mut prev: Vec<PathBuf> = read_mounts()
            .into_iter()
            .filter(MountEntry::is_user_visible)
            .map(|m| m.mount_point)
            .collect();
        let mut last_usb_notify = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(5))
            .unwrap_or_else(std::time::Instant::now);
        loop {
            let mut pfds = [
                libc::pollfd {
                    fd: mount_fd,
                    events: libc::POLLPRI | libc::POLLERR,
                    revents: 0,
                },
                libc::pollfd {
                    fd: uevent_fd.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let nfds: libc::nfds_t = if uevent_fd.is_some() { 2 } else { 1 };
            // SAFETY: `pfds` holds `nfds` valid `pollfd` entries.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, -1) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if pfds[0].revents != 0 {
                let curr: Vec<PathBuf> = read_mounts()
                    .into_iter()
                    .filter(MountEntry::is_user_visible)
                    .map(|m| m.mount_point)
                    .collect();
                for gone in &prev {
                    if !curr.contains(gone) && tx.send(DriveEvent::Leaving(gone.clone())).is_err() {
                        return;
                    }
                }
                if curr != prev {
                    if tx.send(DriveEvent::Changed).is_err() {
                        return;
                    }
                    prev = curr;
                }
            }
            if nfds == 2
                && (pfds[1].revents & libc::POLLIN) != 0
                && let Some(ref ufd) = uevent_fd
                && drain_usb_uevents(ufd.as_raw_fd())
                && last_usb_notify.elapsed() >= std::time::Duration::from_millis(600)
            {
                last_usb_notify = std::time::Instant::now();
                if tx.send(DriveEvent::Phones).is_err() {
                    return;
                }
            }
        }
    });
    rx
}
