//! Linux MTP portable device support (`mtp://`) backed by dynamically loaded `libmtp.so.9`.
//!
//! Uses `libc::dlopen` so Arke builds offline with zero extra crate dependencies and degrades
//! gracefully if `libmtp` is not installed. Devices are opened uncached on demand, storage/folder
//! object IDs are cached by path, and transfers stream straight into the caller's writer via
//! `LIBMTP_Get_File_To_Handler` with cancellation and progress reporting.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_uchar, c_void};
use std::io::Write;
use std::ptr;
use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};

use arke_remote::error::{RemoteError, RemoteResult};
use arke_remote::hub::TransferSink;
use arke_remote::mtp::{Device, Object, Portable, device_key, segments};
use parking_lot::Mutex;

const LIBMTP_FILETYPE_FOLDER: c_int = 0;
const LIBMTP_ERROR_NONE: c_int = 0;
const LIBMTP_ERROR_NO_DEVICE_ATTACHED: c_int = 5;
const LIBMTP_STORAGE_SORTBY_NOTSORTED: c_int = 0;
const LIBMTP_FILES_AND_FOLDERS_ROOT: u32 = 0xffff_ffff;
const LIBMTP_HANDLER_RETURN_OK: u16 = 0;
const LIBMTP_HANDLER_RETURN_ERROR: u16 = 1;
const LIBMTP_HANDLER_RETURN_CANCEL: u16 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
struct LibmtpDeviceEntry {
    vendor: *mut c_char,
    vendor_id: u16,
    product: *mut c_char,
    product_id: u16,
    device_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LibmtpRawDevice {
    device_entry: LibmtpDeviceEntry,
    bus_location: u32,
    devnum: u8,
}

#[repr(C)]
struct LibmtpDeviceStorage {
    id: u32,
    storage_type: u16,
    filesystem_type: u16,
    access_capability: u16,
    max_capacity: u64,
    free_space_in_bytes: u64,
    free_space_in_objects: u64,
    storage_description: *mut c_char,
    volume_identifier: *mut c_char,
    next: *mut LibmtpDeviceStorage,
    prev: *mut LibmtpDeviceStorage,
}

#[repr(C)]
struct LibmtpMtpDevice {
    object_bitsize: u8,
    params: *mut c_void,
    usbinfo: *mut c_void,
    storage: *mut LibmtpDeviceStorage,
    // Remaining fields are not accessed directly.
}

#[repr(C)]
struct LibmtpFile {
    item_id: u32,
    parent_id: u32,
    storage_id: u32,
    filename: *mut c_char,
    filesize: u64,
    modificationdate: libc::time_t,
    filetype: c_int,
    next: *mut LibmtpFile,
}

type MtpDataPutFunc = unsafe extern "C" fn(
    params: *mut c_void,
    priv_data: *mut c_void,
    sendlen: u32,
    data: *mut c_uchar,
    putlen: *mut u32,
) -> u16;

type ProgressFunc = Option<
    unsafe extern "C" fn(sent: u64, total: u64, data: *const c_void) -> c_int,
>;

struct LibMtp {
    _handle: *mut c_void,
    detect_raw_devices: unsafe extern "C" fn(*mut *mut LibmtpRawDevice, *mut c_int) -> c_int,
    open_raw_device_uncached: unsafe extern "C" fn(*mut LibmtpRawDevice) -> *mut LibmtpMtpDevice,
    release_device: unsafe extern "C" fn(*mut LibmtpMtpDevice),
    get_friendlyname: unsafe extern "C" fn(*mut LibmtpMtpDevice) -> *mut c_char,
    get_modelname: unsafe extern "C" fn(*mut LibmtpMtpDevice) -> *mut c_char,
    get_storage: unsafe extern "C" fn(*mut LibmtpMtpDevice, c_int) -> c_int,
    get_files_and_folders: unsafe extern "C" fn(*mut LibmtpMtpDevice, u32, u32) -> *mut LibmtpFile,
    get_file_to_handler: unsafe extern "C" fn(
        *mut LibmtpMtpDevice,
        u32,
        MtpDataPutFunc,
        *mut c_void,
        ProgressFunc,
        *const c_void,
    ) -> c_int,
    destroy_file_t: unsafe extern "C" fn(*mut LibmtpFile),
    free_memory: unsafe extern "C" fn(*mut c_void),
}

// SAFETY: `LibMtp` stores immutable function pointers resolved from a process-lifetime `dlopen`
// handle; all actual libmtp calls are serialized by `MtpState`'s mutex.
unsafe impl Send for LibMtp {}
// SAFETY: same as above.
unsafe impl Sync for LibMtp {}

/// Upper bound on cached MTP path -> ID entries per open device so browsing large photo folders
/// cannot grow the map without limit.
const MTP_CACHE_MAX: usize = 8192;

static LIB_LOADED: OnceLock<Option<LibMtp>> = OnceLock::new();

impl LibMtp {
    fn load() -> Option<&'static Self> {
        LIB_LOADED.get_or_init(Self::try_load).as_ref()
    }

    fn is_loaded() -> bool {
        LIB_LOADED.get().is_some()
    }

    fn try_load() -> Option<Self> {
        let mut handle = ptr::null_mut();
        for soname in [c"libmtp.so.9", c"libmtp.so"] {
            // SAFETY: `soname` is a static NUL-terminated C string.
            handle = unsafe { libc::dlopen(soname.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            log::debug!("libmtp.so.9 not available; mtp:// support disabled");
            return None;
        }
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let cname = concat!($name, "\0");
                // SAFETY: `handle` is valid and `cname` is NUL-terminated.
                let ptr = unsafe { libc::dlsym(handle, cname.as_ptr().cast()) };
                if ptr.is_null() {
                    // SAFETY: releasing handle on incomplete symbol lookup.
                    unsafe { libc::dlclose(handle) };
                    return None;
                }
                // SAFETY: symbol type matches `/usr/include/libmtp.h`.
                unsafe { std::mem::transmute::<*mut c_void, $ty>(ptr) }
            }};
        }

        let init: unsafe extern "C" fn() = sym!("LIBMTP_Init", unsafe extern "C" fn());
        // SAFETY: `LIBMTP_Init` initializes libmtp's internal tables once.
        unsafe { init() };

        Some(Self {
            _handle: handle,
            detect_raw_devices: sym!(
                "LIBMTP_Detect_Raw_Devices",
                unsafe extern "C" fn(*mut *mut LibmtpRawDevice, *mut c_int) -> c_int
            ),
            open_raw_device_uncached: sym!(
                "LIBMTP_Open_Raw_Device_Uncached",
                unsafe extern "C" fn(*mut LibmtpRawDevice) -> *mut LibmtpMtpDevice
            ),
            release_device: sym!(
                "LIBMTP_Release_Device",
                unsafe extern "C" fn(*mut LibmtpMtpDevice)
            ),
            get_friendlyname: sym!(
                "LIBMTP_Get_Friendlyname",
                unsafe extern "C" fn(*mut LibmtpMtpDevice) -> *mut c_char
            ),
            get_modelname: sym!(
                "LIBMTP_Get_Modelname",
                unsafe extern "C" fn(*mut LibmtpMtpDevice) -> *mut c_char
            ),
            get_storage: sym!(
                "LIBMTP_Get_Storage",
                unsafe extern "C" fn(*mut LibmtpMtpDevice, c_int) -> c_int
            ),
            get_files_and_folders: sym!(
                "LIBMTP_Get_Files_And_Folders",
                unsafe extern "C" fn(*mut LibmtpMtpDevice, u32, u32) -> *mut LibmtpFile
            ),
            get_file_to_handler: sym!(
                "LIBMTP_Get_File_To_Handler",
                unsafe extern "C" fn(
                    *mut LibmtpMtpDevice,
                    u32,
                    MtpDataPutFunc,
                    *mut c_void,
                    ProgressFunc,
                    *const c_void,
                ) -> c_int
            ),
            destroy_file_t: sym!(
                "LIBMTP_destroy_file_t",
                unsafe extern "C" fn(*mut LibmtpFile)
            ),
            free_memory: sym!("LIBMTP_FreeMemory", unsafe extern "C" fn(*mut c_void)),
        })
    }

    fn take_owned_string(&self, ptr: *mut c_char) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is a libmtp-allocated NUL-terminated C string.
        let s = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .trim()
            .to_owned();
        // SAFETY: `ptr` was returned by libmtp and must be freed with `LIBMTP_FreeMemory`.
        unsafe { (self.free_memory)(ptr.cast()) };
        (!s.is_empty()).then_some(s)
    }
}

fn cstr_opt(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `ptr` points to a valid NUL-terminated C string.
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .trim()
        .to_owned();
    (!s.is_empty()).then_some(s)
}

#[derive(Clone)]
struct CachedEntry {
    storage_id: u32,
    item_id: u32,
    object: Object,
}

/// Fast sysfs/udev check for whether any USB device looks like an MTP/PTP phone or camera.
/// Avoids eagerly `dlopen`-ing `libmtp.so.9` (plus `libusb`/`libgcrypt`) at startup when no
/// portable device is connected.
fn has_usb_mtp_candidate() -> bool {
    if let Ok(rd) = std::fs::read_dir("/sys/bus/usb/devices") {
        for entry in rd.flatten() {
            let p = entry.path();
            if let Ok(cls) = std::fs::read_to_string(p.join("bInterfaceClass")) {
                let cls = cls.trim();
                // 06 = Still Imaging (PTP/MTP standard).
                if cls == "06" {
                    return true;
                }
                if let Ok(name) = std::fs::read_to_string(p.join("interface"))
                    && name.to_ascii_lowercase().contains("mtp")
                {
                    return true;
                }
                // Android / MS OS descriptor MTP interfaces often expose ff/ff/00.
                if cls == "ff"
                    && std::fs::read_to_string(p.join("bInterfaceSubClass"))
                        .is_ok_and(|s| s.trim() == "ff")
                    && std::fs::read_to_string(p.join("bInterfaceProtocol"))
                        .is_ok_and(|s| s.trim() == "00")
                {
                    return true;
                }
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir("/run/udev/data") {
        for entry in rd.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("c189:")
                && std::fs::read_to_string(entry.path())
                    .is_ok_and(|text| text.contains("ID_MTP_DEVICE=1"))
            {
                return true;
            }
        }
    }
    false
}

struct OpenDevice {
    key: String,
    ptr: *mut LibmtpMtpDevice,
    /// Maps normalized path (e.g. `Internal storage` or `Internal storage/DCIM`) to its MTP IDs.
    cache: HashMap<String, CachedEntry>,
}

// SAFETY: `OpenDevice` is only accessed while holding `MtpState`'s mutex.
unsafe impl Send for OpenDevice {}

impl OpenDevice {
    fn close(self, lib: &LibMtp) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was returned by `LIBMTP_Open_Raw_Device_Uncached`.
            unsafe { (lib.release_device)(self.ptr) };
        }
    }
}

#[derive(Default)]
struct MtpState {
    open: Option<OpenDevice>,
}

/// Linux MTP backend implementing [`Portable`] via `libmtp`.
#[derive(Default)]
pub struct LinuxPortable {
    state: Mutex<MtpState>,
}

impl Drop for LinuxPortable {
    fn drop(&mut self) {
        if let Some(open) = self.state.get_mut().open.take()
            && let Some(lib) = LibMtp::load()
        {
            open.close(lib);
        }
    }
}

struct DetectedRaw {
    key: String,
    name: String,
    raw: LibmtpRawDevice,
}

fn detect_devices(lib: &LibMtp) -> RemoteResult<Vec<DetectedRaw>> {
    let mut raw_ptr: *mut LibmtpRawDevice = ptr::null_mut();
    let mut count: c_int = 0;
    // SAFETY: passes valid out-pointers to `LIBMTP_Detect_Raw_Devices`.
    let rc = unsafe { (lib.detect_raw_devices)(&raw mut raw_ptr, &raw mut count) };
    if rc == LIBMTP_ERROR_NO_DEVICE_ATTACHED || count <= 0 || raw_ptr.is_null() {
        if !raw_ptr.is_null() {
            // SAFETY: freeing libmtp-allocated array.
            unsafe { (lib.free_memory)(raw_ptr.cast()) };
        }
        return Ok(Vec::new());
    }
    if rc != LIBMTP_ERROR_NONE {
        if !raw_ptr.is_null() {
            // SAFETY: freeing libmtp-allocated array.
            unsafe { (lib.free_memory)(raw_ptr.cast()) };
        }
        return Err(RemoteError::Server(format!("libmtp detect error {rc}")));
    }

    let len = usize::try_from(count).unwrap_or(0);
    // SAFETY: `raw_ptr` points to `len` initialized `LibmtpRawDevice` entries.
    let slice = unsafe { std::slice::from_raw_parts(raw_ptr, len) };
    let mut out = Vec::with_capacity(len);
    for &raw in slice {
        let product = cstr_opt(raw.device_entry.product);
        let vendor = cstr_opt(raw.device_entry.vendor);
        let name = match (vendor, product) {
            (Some(v), Some(p)) if !p.to_ascii_lowercase().starts_with(&v.to_ascii_lowercase()) => {
                format!("{v} {p}")
            }
            (_, Some(p)) => p,
            (Some(v), None) => v,
            (None, None) => "MTP Device".to_owned(),
        };
        let usb_id = format!(
            "usb:{:04x}:{:04x}:{:03}:{:03}",
            raw.device_entry.vendor_id, raw.device_entry.product_id, raw.bus_location, raw.devnum
        );
        let key = device_key(&name, &usb_id);
        out.push(DetectedRaw { key, name, raw });
    }
    // SAFETY: freeing libmtp-allocated raw device array.
    unsafe { (lib.free_memory)(raw_ptr.cast()) };
    Ok(out)
}

fn ensure_open<'a>(
    lib: &LibMtp,
    state: &'a mut MtpState,
    key: &str,
) -> RemoteResult<&'a mut OpenDevice> {
    if state.open.as_ref().is_some_and(|d| d.key == key) {
        return state.open.as_mut().ok_or(RemoteError::DeviceGone);
    }
    if let Some(prev) = state.open.take() {
        prev.close(lib);
    }

    let detected = detect_devices(lib)?;
    let Some(mut target) = detected.into_iter().find(|d| d.key == key) else {
        return Err(RemoteError::DeviceGone);
    };

    // SAFETY: `target.raw` is a valid `LibmtpRawDevice` copy from `LIBMTP_Detect_Raw_Devices`.
    let dev_ptr = unsafe { (lib.open_raw_device_uncached)(&raw mut target.raw) };
    if dev_ptr.is_null() {
        return Err(RemoteError::Locked);
    }

    // Query storages once on open; a locked Android phone typically exposes zero storages.
    // SAFETY: `dev_ptr` is a valid opened device handle.
    let _ = unsafe { (lib.get_storage)(dev_ptr, LIBMTP_STORAGE_SORTBY_NOTSORTED) };

    // Read friendly/model names only for diagnostics (keeping `key` stable).
    let _ = lib.take_owned_string(
        // SAFETY: `dev_ptr` is valid.
        unsafe { (lib.get_friendlyname)(dev_ptr) },
    );
    let _ = lib.take_owned_string(
        // SAFETY: `dev_ptr` is valid.
        unsafe { (lib.get_modelname)(dev_ptr) },
    );

    state.open = Some(OpenDevice {
        key: key.to_owned(),
        ptr: dev_ptr,
        cache: HashMap::new(),
    });
    state.open.as_mut().ok_or(RemoteError::DeviceGone)
}

fn list_storages(lib: &LibMtp, dev: &mut OpenDevice) -> RemoteResult<Vec<Object>> {
    // SAFETY: `dev.ptr` is an opened `LibmtpMtpDevice`.
    let rc = unsafe { (lib.get_storage)(dev.ptr, LIBMTP_STORAGE_SORTBY_NOTSORTED) };
    if rc != 0 {
        return Err(RemoteError::Locked);
    }
    // SAFETY: `dev.ptr` is valid and non-null.
    let mut cur = unsafe { (*dev.ptr).storage };
    if cur.is_null() {
        return Err(RemoteError::Locked);
    }
    let mut out = Vec::new();
    let mut index = 1u32;
    while !cur.is_null() {
        // SAFETY: `cur` walks libmtp's singly-linked storage list.
        let st = unsafe { &*cur };
        let name = cstr_opt(st.storage_description)
            .or_else(|| cstr_opt(st.volume_identifier))
            .unwrap_or_else(|| format!("Storage {index}"));
        let obj = Object {
            name: name.clone(),
            is_folder: true,
            size: 0,
            modified: None,
        };
        dev.cache.insert(
            name,
            CachedEntry {
                storage_id: st.id,
                item_id: LIBMTP_FILES_AND_FOLDERS_ROOT,
                object: obj.clone(),
            },
        );
        out.push(obj);
        index += 1;
        cur = st.next;
    }
    Ok(out)
}

fn list_folder(
    lib: &LibMtp,
    dev: &mut OpenDevice,
    folder_key: &str,
    storage_id: u32,
    parent_id: u32,
) -> RemoteResult<Vec<Object>> {
    // SAFETY: `dev.ptr` is a valid opened device handle.
    let mut cur = unsafe { (lib.get_files_and_folders)(dev.ptr, storage_id, parent_id) };
    let mut out = Vec::new();
    while !cur.is_null() {
        // SAFETY: `cur` is a valid node in libmtp's returned linked list.
        let (next, item_id, f_storage, is_folder, size, mtime, name) = unsafe {
            let f = &*cur;
            (
                f.next,
                f.item_id,
                f.storage_id,
                f.filetype == LIBMTP_FILETYPE_FOLDER,
                f.filesize,
                f.modificationdate,
                cstr_opt(f.filename),
            )
        };
        // SAFETY: each `LIBMTP_file_t` node returned by `Get_Files_And_Folders` must be destroyed.
        unsafe { (lib.destroy_file_t)(cur) };
        cur = next;

        let Some(name) = name else {
            continue;
        };
        let modified = u64::try_from(mtime)
            .ok()
            .filter(|&s| s > 0)
            .map(|s| UNIX_EPOCH + Duration::from_secs(s));
        let obj = Object {
            name: name.clone(),
            is_folder,
            size: if is_folder { 0 } else { size },
            modified,
        };
        let child_path = if folder_key.is_empty() {
            name
        } else {
            format!("{folder_key}/{name}")
        };
        if dev.cache.len() >= MTP_CACHE_MAX {
            dev.cache.clear();
        }
        dev.cache.insert(
            child_path,
            CachedEntry {
                storage_id: f_storage,
                item_id,
                object: obj.clone(),
            },
        );
        out.push(obj);
    }
    Ok(out)
}

fn resolve_entry(lib: &LibMtp, dev: &mut OpenDevice, path: &str) -> RemoteResult<CachedEntry> {
    let segs = segments(path);
    if segs.is_empty() {
        return Err(RemoteError::NotFound);
    }
    let full_key = segs.join("/");
    if let Some(hit) = dev.cache.get(&full_key) {
        return Ok(hit.clone());
    }

    // Ensure storages are loaded first.
    if !dev.cache.contains_key(segs[0]) {
        list_storages(lib, dev)?;
    }
    let mut cur_path = segs[0].to_owned();
    let mut cur_entry = dev
        .cache
        .get(&cur_path)
        .cloned()
        .ok_or(RemoteError::NotFound)?;

    for &part in &segs[1..] {
        let next_path = format!("{cur_path}/{part}");
        if let Some(hit) = dev.cache.get(&next_path) {
            cur_entry = hit.clone();
            cur_path = next_path;
            continue;
        }
        if !cur_entry.object.is_folder {
            return Err(RemoteError::NotFound);
        }
        list_folder(lib, dev, &cur_path, cur_entry.storage_id, cur_entry.item_id)?;
        cur_entry = dev
            .cache
            .get(&next_path)
            .cloned()
            .ok_or(RemoteError::NotFound)?;
        cur_path = next_path;
    }
    Ok(cur_entry)
}

struct ReadCtx<'a> {
    out: &'a mut dyn Write,
    sink: &'a dyn TransferSink,
    max: u64,
    written: u64,
    error: Option<RemoteError>,
}

unsafe extern "C" fn mtp_put_callback(
    _params: *mut c_void,
    priv_data: *mut c_void,
    sendlen: u32,
    data: *mut c_uchar,
    putlen: *mut u32,
) -> u16 {
    if priv_data.is_null() {
        return LIBMTP_HANDLER_RETURN_ERROR;
    }
    // SAFETY: `priv_data` points to the live `ReadCtx` on the stack of `read()`.
    let ctx = unsafe { &mut *priv_data.cast::<ReadCtx<'_>>() };
    if ctx.sink.cancelled() {
        ctx.error = Some(RemoteError::Cancelled);
        return LIBMTP_HANDLER_RETURN_CANCEL;
    }
    if sendlen == 0 || data.is_null() {
        if !putlen.is_null() {
            // SAFETY: `putlen` is provided by libmtp.
            unsafe { *putlen = 0 };
        }
        return LIBMTP_HANDLER_RETURN_OK;
    }
    let len_u64 = u64::from(sendlen);
    if ctx.written.saturating_add(len_u64) > ctx.max {
        ctx.error = Some(RemoteError::TooLarge);
        return LIBMTP_HANDLER_RETURN_CANCEL;
    }
    // SAFETY: `data` points to `sendlen` readable bytes from libmtp.
    let slice = unsafe { std::slice::from_raw_parts(data, sendlen as usize) };
    if let Err(err) = ctx.out.write_all(slice) {
        ctx.error = Some(RemoteError::Local(err));
        return LIBMTP_HANDLER_RETURN_ERROR;
    }
    ctx.written = ctx.written.saturating_add(len_u64);
    ctx.sink.add_bytes(len_u64);
    if !putlen.is_null() {
        // SAFETY: `putlen` is provided by libmtp.
        unsafe { *putlen = sendlen };
    }
    LIBMTP_HANDLER_RETURN_OK
}

impl Portable for LinuxPortable {
    fn devices(&self) -> RemoteResult<Vec<Device>> {
        if !LibMtp::is_loaded() && !has_usb_mtp_candidate() {
            return Ok(Vec::new());
        }
        let Some(lib) = LibMtp::load() else {
            return Ok(Vec::new());
        };
        let mut state = self.state.lock();
        let raw = detect_devices(lib)?;
        if raw.is_empty()
            && let Some(prev) = state.open.take()
        {
            prev.close(lib);
        }
        Ok(raw
            .into_iter()
            .map(|d| Device {
                key: d.key,
                name: d.name,
            })
            .collect())
    }

    fn list(&self, device: &str, path: &str) -> RemoteResult<Vec<Object>> {
        let Some(lib) = LibMtp::load() else {
            return Err(RemoteError::DeviceGone);
        };
        let mut state = self.state.lock();
        let dev = ensure_open(lib, &mut state, device)?;
        let segs = segments(path);
        if segs.is_empty() {
            let res = list_storages(lib, dev);
            if matches!(res, Err(RemoteError::DeviceGone))
                && let Some(prev) = state.open.take()
            {
                prev.close(lib);
            }
            return res;
        }
        let entry = resolve_entry(lib, dev, path)?;
        if !entry.object.is_folder {
            return Err(RemoteError::NotFound);
        }
        let folder_key = segs.join("/");
        list_folder(lib, dev, &folder_key, entry.storage_id, entry.item_id)
    }

    fn stat(&self, device: &str, path: &str) -> RemoteResult<Object> {
        let Some(lib) = LibMtp::load() else {
            return Err(RemoteError::DeviceGone);
        };
        let mut state = self.state.lock();
        let dev = ensure_open(lib, &mut state, device)?;
        let segs = segments(path);
        if segs.is_empty() {
            return Ok(Object {
                name: String::new(),
                is_folder: true,
                size: 0,
                modified: None,
            });
        }
        Ok(resolve_entry(lib, dev, path)?.object)
    }

    fn read(
        &self,
        device: &str,
        path: &str,
        out: &mut dyn Write,
        max: u64,
        sink: &dyn TransferSink,
    ) -> RemoteResult<u64> {
        let Some(lib) = LibMtp::load() else {
            return Err(RemoteError::DeviceGone);
        };
        let mut state = self.state.lock();
        let dev = ensure_open(lib, &mut state, device)?;
        let entry = resolve_entry(lib, dev, path)?;
        if entry.object.is_folder {
            return Err(RemoteError::NotFound);
        }
        if entry.object.size > max {
            return Err(RemoteError::TooLarge);
        }
        let mut ctx = ReadCtx {
            out,
            sink,
            max,
            written: 0,
            error: None,
        };
        let ctx_ptr: *mut c_void = (&raw mut ctx).cast();
        // SAFETY: `dev.ptr` is valid and `ctx_ptr` stays valid for the duration of the synchronous
        // `LIBMTP_Get_File_To_Handler` call.
        let rc = unsafe {
            (lib.get_file_to_handler)(
                dev.ptr,
                entry.item_id,
                mtp_put_callback,
                ctx_ptr,
                None,
                ptr::null(),
            )
        };
        if let Some(err) = ctx.error {
            return Err(err);
        }
        if rc != 0 {
            if sink.cancelled() {
                return Err(RemoteError::Cancelled);
            }
            return Err(RemoteError::Lost);
        }
        Ok(ctx.written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libmtp_loads_and_enumerates_without_panicking() {
        let portable = LinuxPortable::default();
        // Whether or not a phone is plugged in, `devices()` must succeed cleanly.
        let res = portable.devices();
        assert!(res.is_ok(), "unexpected error: {res:?}");
    }
}
