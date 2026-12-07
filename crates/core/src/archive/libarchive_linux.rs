//! System `libarchive.so.13` loaded at runtime for RAR and xz / bzip2 / zstd tar archives.
//!
//! Only the reading side is used; extracted entries pass through the shared checks in
//! `archive.rs` (safe relative paths, no overwrite, links skipped). Compression filters are
//! enabled individually instead of `archive_read_support_filter_all` so external programs on
//! `PATH` are never spawned implicitly.

use super::{
    ArchiveError, ArchiveItem, ArchiveKind, ArchiveListing, ExtractOptions, ExtractProgress,
    ExtractSummary, SystemReaderError, cancelled, display_name, rar_volumes, safe_relative_path,
    write_new_file,
};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// `struct archive` (opaque).
#[repr(C)]
pub(super) struct RawArchive {
    _opaque: [u8; 0],
}

/// `struct archive_entry` (opaque).
#[repr(C)]
pub(super) struct RawEntry {
    _opaque: [u8; 0],
}

const ARCHIVE_EOF: c_int = 1;
const ARCHIVE_OK: c_int = 0;
const ARCHIVE_WARN: c_int = -20;
const ARCHIVE_FATAL: c_int = -30;

/// File type bits of `archive_entry_filetype` (`mode_t` = `u32` on Linux).
const AE_IFMT: u32 = 0o170_000;
const AE_IFREG: u32 = 0o100_000;
const AE_IFDIR: u32 = 0o040_000;
const BLOCK_SIZE: usize = 64 * 1024;

/// The libarchive C functions loaded from `libarchive.so.13`.
pub(super) struct Api {
    _lib: libloading::Library,
    read_new: unsafe extern "C" fn() -> *mut RawArchive,
    read_free: unsafe extern "C" fn(*mut RawArchive) -> c_int,
    support_format_rar: unsafe extern "C" fn(*mut RawArchive) -> c_int,
    support_format_rar5: unsafe extern "C" fn(*mut RawArchive) -> c_int,
    support_format_tar: unsafe extern "C" fn(*mut RawArchive) -> c_int,
    support_filter_xz: unsafe extern "C" fn(*mut RawArchive) -> c_int,
    support_filter_bzip2: unsafe extern "C" fn(*mut RawArchive) -> c_int,
    support_filter_zstd: unsafe extern "C" fn(*mut RawArchive) -> c_int,
    open_filenames: unsafe extern "C" fn(*mut RawArchive, *const *const c_char, usize) -> c_int,
    next_header: unsafe extern "C" fn(*mut RawArchive, *mut *mut RawEntry) -> c_int,
    read_data: unsafe extern "C" fn(*mut RawArchive, *mut c_void, usize) -> isize,
    error_string: unsafe extern "C" fn(*mut RawArchive) -> *const c_char,
    filter_bytes: unsafe extern "C" fn(*mut RawArchive, c_int) -> i64,
    has_encrypted_entries: unsafe extern "C" fn(*mut RawArchive) -> c_int,
    entry_pathname_utf8: unsafe extern "C" fn(*mut RawEntry) -> *const c_char,
    entry_pathname: unsafe extern "C" fn(*mut RawEntry) -> *const c_char,
    entry_size: unsafe extern "C" fn(*mut RawEntry) -> i64,
    entry_filetype: unsafe extern "C" fn(*mut RawEntry) -> u32,
    entry_hardlink: unsafe extern "C" fn(*mut RawEntry) -> *const c_char,
    entry_is_encrypted: unsafe extern "C" fn(*mut RawEntry) -> c_int,
}

// SAFETY: libarchive functions are resolved once and stored in a process-global static; each
// archive handle is created and used on a single thread.
unsafe impl Send for Api {}
// SAFETY: see above; function pointers and the kept library handle are immutable.
unsafe impl Sync for Api {}

/// Loads one symbol from `lib` with a concrete C function pointer signature.
///
/// # Safety
/// `T` must match the exact C ABI signature of `name` in libarchive 3.x.
unsafe fn sym<T: Copy>(lib: &libloading::Library, name: &[u8]) -> Option<T> {
    // SAFETY: caller guarantees `name` is NUL-terminated and matches `T`'s C ABI.
    let s: libloading::Symbol<'_, T> = unsafe { lib.get(name) }.ok()?;
    Some(*s)
}

impl Api {
    fn load() -> Option<Self> {
        let lib = ["libarchive.so.13", "libarchive.so"]
            .into_iter()
            .find_map(|name| {
                // SAFETY: loading the system libarchive shared library by soname.
                unsafe { libloading::Library::new(name) }.ok()
            })?;
        // SAFETY: each symbol below matches libarchive 3.x's stable C API in archive.h /
        // archive_entry.h; `_lib` stays alive inside `Self` for the rest of the process.
        let read_new = unsafe { sym(&lib, b"archive_read_new\0") }?;
        // SAFETY: see above.
        let read_free = unsafe { sym(&lib, b"archive_read_free\0") }?;
        // SAFETY: see above.
        let support_format_rar = unsafe { sym(&lib, b"archive_read_support_format_rar\0") }?;
        // SAFETY: see above.
        let support_format_rar5 = unsafe { sym(&lib, b"archive_read_support_format_rar5\0") }?;
        // SAFETY: see above.
        let support_format_tar = unsafe { sym(&lib, b"archive_read_support_format_tar\0") }?;
        // SAFETY: see above.
        let support_filter_xz = unsafe { sym(&lib, b"archive_read_support_filter_xz\0") }?;
        // SAFETY: see above.
        let support_filter_bzip2 = unsafe { sym(&lib, b"archive_read_support_filter_bzip2\0") }?;
        // SAFETY: see above.
        let support_filter_zstd = unsafe { sym(&lib, b"archive_read_support_filter_zstd\0") }?;
        // SAFETY: see above.
        let open_filenames = unsafe { sym(&lib, b"archive_read_open_filenames\0") }?;
        // SAFETY: see above.
        let next_header = unsafe { sym(&lib, b"archive_read_next_header\0") }?;
        // SAFETY: see above.
        let read_data = unsafe { sym(&lib, b"archive_read_data\0") }?;
        // SAFETY: see above.
        let error_string = unsafe { sym(&lib, b"archive_error_string\0") }?;
        // SAFETY: see above.
        let filter_bytes = unsafe { sym(&lib, b"archive_filter_bytes\0") }?;
        // SAFETY: see above.
        let has_encrypted_entries = unsafe { sym(&lib, b"archive_read_has_encrypted_entries\0") }?;
        // SAFETY: see above.
        let entry_pathname_utf8 = unsafe { sym(&lib, b"archive_entry_pathname_utf8\0") }?;
        // SAFETY: see above.
        let entry_pathname = unsafe { sym(&lib, b"archive_entry_pathname\0") }?;
        // SAFETY: see above.
        let entry_size = unsafe { sym(&lib, b"archive_entry_size\0") }?;
        // SAFETY: see above.
        let entry_filetype = unsafe { sym(&lib, b"archive_entry_filetype\0") }?;
        // SAFETY: see above.
        let entry_hardlink = unsafe { sym(&lib, b"archive_entry_hardlink\0") }?;
        // SAFETY: see above.
        let entry_is_encrypted = unsafe { sym(&lib, b"archive_entry_is_encrypted\0") }?;
        Some(Self {
            _lib: lib,
            read_new,
            read_free,
            support_format_rar,
            support_format_rar5,
            support_format_tar,
            support_filter_xz,
            support_filter_bzip2,
            support_filter_zstd,
            open_filenames,
            next_header,
            read_data,
            error_string,
            filter_bytes,
            has_encrypted_entries,
            entry_pathname_utf8,
            entry_pathname,
            entry_size,
            entry_filetype,
            entry_hardlink,
            entry_is_encrypted,
        })
    }
}

/// System `libarchive.so.13` API, loaded once.
pub(super) fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(Api::load).as_ref()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryType {
    File,
    Dir,
    Other,
}

struct Header {
    name: Vec<u8>,
    size: u64,
    kind: EntryType,
    encrypted: bool,
}

struct Reader<'a> {
    api: &'static Api,
    raw: *mut RawArchive,
    position: Arc<AtomicU64>,
    started: bool,
    fatal: bool,
    decode_legacy: &'a dyn Fn(&[u8]) -> String,
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `archive_read_new` and is freed once here.
        unsafe { (self.api.read_free)(self.raw) };
    }
}

impl<'a> Reader<'a> {
    fn open(
        api: &'static Api,
        kind: ArchiveKind,
        volumes: &[PathBuf],
        decode_legacy: &'a dyn Fn(&[u8]) -> String,
    ) -> Result<Self, ArchiveError> {
        // SAFETY: no preconditions; null is checked below.
        let raw = unsafe { (api.read_new)() };
        if raw.is_null() {
            return Err(ArchiveError::CorruptSystem {
                source: SystemReaderError {
                    code: ARCHIVE_FATAL,
                    message: "archive_read_new failed".into(),
                },
            });
        }
        let mut reader = Self {
            api,
            raw,
            position: Arc::default(),
            started: false,
            fatal: false,
            decode_legacy,
        };
        let enable: &[unsafe extern "C" fn(*mut RawArchive) -> c_int] = match kind {
            ArchiveKind::Rar => &[api.support_format_rar, api.support_format_rar5],
            ArchiveKind::TarXz => &[api.support_format_tar, api.support_filter_xz],
            ArchiveKind::TarBz2 => &[api.support_format_tar, api.support_filter_bzip2],
            ArchiveKind::TarZst => &[api.support_format_tar, api.support_filter_zstd],
            ArchiveKind::Zip | ArchiveKind::Tar | ArchiveKind::TarGz | ArchiveKind::SevenZip => &[],
        };
        for support in enable {
            // SAFETY: `raw` is a fresh unopened handle.
            let status = unsafe { support(raw) };
            if status != ARCHIVE_OK {
                return Err(ArchiveError::SystemUnsupported {
                    format: kind.label(),
                    source: reader.error(status),
                });
            }
        }
        let mut cpaths = Vec::with_capacity(volumes.len());
        for v in volumes {
            let Ok(cstr) = CString::new(v.as_os_str().as_bytes()) else {
                return Err(ArchiveError::Open {
                    path: v.clone(),
                    source: io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"),
                });
            };
            cpaths.push(cstr);
        }
        let mut ptrs: Vec<*const c_char> = cpaths.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        // SAFETY: `ptrs` is a NULL-terminated array of NUL-terminated paths alive for the call.
        let status = unsafe { (api.open_filenames)(raw, ptrs.as_ptr(), BLOCK_SIZE) };
        if status != ARCHIVE_OK && status != ARCHIVE_WARN {
            reader.fatal |= status == ARCHIVE_FATAL;
            return Err(reader.classify(kind, status, true));
        }
        Ok(reader)
    }

    fn error(&self, code: c_int) -> SystemReaderError {
        // SAFETY: `raw` is valid; returned string is owned by the handle.
        let text = unsafe { (self.api.error_string)(self.raw) };
        let message = if text.is_null() {
            format!("libarchive error {code}")
        } else {
            // SAFETY: non-null NUL-terminated string from libarchive.
            let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
            match std::str::from_utf8(bytes) {
                Ok(s) => s.to_owned(),
                Err(_) => (self.decode_legacy)(bytes),
            }
        };
        SystemReaderError { code, message }
    }

    fn classify(&self, kind: ArchiveKind, code: c_int, opening: bool) -> ArchiveError {
        let source = self.error(code);
        // SAFETY: `raw` is valid and not fatal (checked first).
        let encrypted = !self.fatal && unsafe { (self.api.has_encrypted_entries)(self.raw) } > 0;
        if encrypted || source.message.to_ascii_lowercase().contains("encrypt") {
            ArchiveError::Encrypted
        } else if opening {
            ArchiveError::NotSystemFormat {
                format: kind.label(),
                source,
            }
        } else {
            ArchiveError::CorruptSystem { source }
        }
    }

    fn next(&mut self, kind: ArchiveKind) -> Result<Option<Header>, ArchiveError> {
        if self.fatal {
            return Err(ArchiveError::CorruptSystem {
                source: self.error(ARCHIVE_FATAL),
            });
        }
        let mut entry = std::ptr::null_mut();
        // SAFETY: `raw` is open and not fatal; `entry` receives an entry pointer owned by handle.
        let status = unsafe { (self.api.next_header)(self.raw, &raw mut entry) };
        self.fatal |= status == ARCHIVE_FATAL;
        self.update_position();
        match status {
            ARCHIVE_EOF => return Ok(None),
            ARCHIVE_OK | ARCHIVE_WARN if !entry.is_null() => {}
            status => return Err(self.classify(kind, status, !self.started)),
        }
        self.started = true;
        // SAFETY: `entry` is valid until the next `next_header` call.
        Ok(Some(unsafe { self.header(entry) }))
    }

    /// Copies the current entry's fields out before the next header read.
    ///
    /// # Safety
    /// `entry` must be the non-null pointer returned by the latest successful `next_header`.
    unsafe fn header(&self, entry: *mut RawEntry) -> Header {
        let api = self.api;
        // SAFETY: `entry` is valid per caller contract.
        let utf8 = unsafe { (api.entry_pathname_utf8)(entry) };
        let name = if utf8.is_null() {
            // SAFETY: `entry` is valid per caller contract.
            let narrow = unsafe { (api.entry_pathname)(entry) };
            if narrow.is_null() {
                Vec::new()
            } else {
                // SAFETY: non-null NUL-terminated string owned by `entry`.
                unsafe { CStr::from_ptr(narrow) }.to_bytes().to_vec()
            }
        } else {
            // SAFETY: non-null NUL-terminated string owned by `entry`.
            unsafe { CStr::from_ptr(utf8) }.to_bytes().to_vec()
        };
        // SAFETY: `entry` is valid per caller contract.
        let hardlink = !unsafe { (api.entry_hardlink)(entry) }.is_null();
        // SAFETY: `entry` is valid per caller contract.
        let filetype = unsafe { (api.entry_filetype)(entry) };
        let kind = match filetype & AE_IFMT {
            _ if hardlink => EntryType::Other,
            AE_IFREG => EntryType::File,
            AE_IFDIR => EntryType::Dir,
            _ => EntryType::Other,
        };
        // SAFETY: `entry` is valid per caller contract.
        let size = unsafe { (api.entry_size)(entry) };
        // SAFETY: `entry` is valid per caller contract.
        let encrypted = unsafe { (api.entry_is_encrypted)(entry) } != 0;
        Header {
            name,
            size: u64::try_from(size).unwrap_or(0),
            kind,
            encrypted,
        }
    }

    fn update_position(&self) {
        if self.fatal {
            return;
        }
        // SAFETY: `raw` is valid and not fatal.
        let bytes = unsafe { (self.api.filter_bytes)(self.raw, -1) };
        self.position
            .store(u64::try_from(bytes).unwrap_or(0), Ordering::Relaxed);
    }
}

impl Read for Reader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.fatal {
            return Err(io::Error::other(self.error(ARCHIVE_FATAL)));
        }
        // SAFETY: `buf` is valid for `buf.len()` writable bytes.
        let n = unsafe { (self.api.read_data)(self.raw, buf.as_mut_ptr().cast(), buf.len()) };
        let Ok(n) = usize::try_from(n) else {
            let code = c_int::try_from(n).unwrap_or(ARCHIVE_FATAL);
            self.fatal |= code == ARCHIVE_FATAL;
            return Err(io::Error::other(self.error(code)));
        };
        self.update_position();
        Ok(n)
    }
}

fn volumes_for(kind: ArchiveKind, path: &Path) -> Vec<PathBuf> {
    if kind == ArchiveKind::Rar {
        rar_volumes(path)
    } else {
        vec![path.to_path_buf()]
    }
}

/// Lists entries of a libarchive-handled archive, stopping at `max`.
pub(super) fn list(
    api: &'static Api,
    kind: ArchiveKind,
    path: &Path,
    max: usize,
    decode_legacy: &dyn Fn(&[u8]) -> String,
) -> Result<ArchiveListing, ArchiveError> {
    let mut reader = Reader::open(api, kind, &volumes_for(kind, path), decode_legacy)?;
    let mut listing = ArchiveListing {
        complete: true,
        ..ArchiveListing::default()
    };
    while let Some(header) = reader.next(kind)? {
        if header.kind == EntryType::Other {
            continue;
        }
        if listing.is_full(max) {
            listing.complete = false;
            break;
        }
        let is_dir = header.kind == EntryType::Dir;
        let item = ArchiveItem {
            path: display_name(&header.name, decode_legacy),
            size: if is_dir { 0 } else { header.size },
            is_dir,
        };
        listing.push(item, max);
    }
    Ok(listing)
}

/// Extracts entries of a libarchive-handled archive with shared safety checks.
pub(super) fn extract(
    api: &'static Api,
    kind: ArchiveKind,
    archive: &Path,
    dest: &Path,
    opts: &ExtractOptions<'_>,
) -> Result<ExtractSummary, ArchiveError> {
    let volumes = volumes_for(kind, archive);
    let total = volumes
        .iter()
        .filter_map(|p| fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();
    let mut reader = Reader::open(api, kind, &volumes, opts.decode_legacy)?;
    let mut summary = ExtractSummary::default();
    let mut progress = ExtractProgress {
        total,
        ..ExtractProgress::default()
    };
    (opts.progress)(progress);
    while let Some(header) = reader.next(kind)? {
        progress.done = reader.position.load(Ordering::Relaxed).min(total);
        (opts.progress)(progress);
        if cancelled(opts) {
            summary.cancelled = true;
            return Ok(summary);
        }
        let Some(rel) = safe_relative_path(&header.name, opts.decode_legacy) else {
            summary.skipped_unsafe += 1;
            continue;
        };
        let target = dest.join(&rel);
        match header.kind {
            EntryType::Dir => {
                fs::create_dir_all(&target).map_err(|source| ArchiveError::Create {
                    path: target.clone(),
                    source,
                })?;
                summary.dirs += 1;
            }
            EntryType::File => {
                if header.encrypted {
                    return Err(ArchiveError::Encrypted);
                }
                let position = Arc::clone(&reader.position);
                let mut on_bytes = |_: u64| {
                    progress.done = position.load(Ordering::Relaxed).min(total);
                    (opts.progress)(progress);
                };
                write_new_file(&target, &mut reader, None, &mut on_bytes, opts)?
                    .count(&mut summary);
                progress.files = summary.files;
            }
            EntryType::Other => summary.skipped_unsafe += 1,
        }
    }
    summary.cancelled = cancelled(opts);
    if !summary.cancelled {
        progress.done = total;
        (opts.progress)(progress);
    }
    Ok(summary)
}
