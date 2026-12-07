//! Linux Quick Look video playback backend (`--video-host`).
//!
//! Decodes video via `ffmpeg` into a 3-slot POSIX shared-memory BGRA ring (`/dev/shm/arke-vid-*`)
//! and plays audio through dynamically loaded `libpulse-simple.so.0` (PipeWire/PulseAudio) with
//! instant software volume/mute, pause, and seek support.

use std::ffi::{CString, c_char, c_int, c_void};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

const RING_SLOTS: usize = 3;
const MAX_VIDEO_W: u32 = 1920;
const MAX_VIDEO_H: u32 = 1080;
const AUDIO_RATE: u32 = 48_000;
const AUDIO_CHANNELS: u8 = 2;
/// 20 ms of 48 kHz stereo signed 16-bit PCM.
const AUDIO_CHUNK_BYTES: usize = (AUDIO_RATE as usize * AUDIO_CHANNELS as usize * 2) / 50;

const PA_SAMPLE_S16LE: c_int = 3;
const PA_STREAM_PLAYBACK: c_int = 1;

static NEXT_SHM_SEQ: AtomicU64 = AtomicU64::new(1);

/// Request to open a video in the host process.
pub struct OpenRequest<'a> {
    /// Video file path.
    pub path: &'a Path,
    /// Unused on Linux (GPU adapter LUID on Windows).
    pub adapter_luid: u64,
    /// Arke UI process ID.
    pub arke_pid: u32,
    /// Maximum display width in device pixels.
    pub max_width: u32,
    /// Maximum display height in device pixels.
    pub max_height: u32,
}

/// Metadata and shared-memory ring handles returned when a video opens.
#[derive(Clone, Debug, PartialEq)]
pub struct Opened {
    /// Decoded frame width in pixels.
    pub width: u32,
    /// Decoded frame height in pixels.
    pub height: u32,
    /// Duration in seconds, if known.
    pub duration: Option<f64>,
    /// Whether the media has an audio stream.
    pub has_audio: bool,
    /// Shared-memory ring handles (`arke-vid-{handle:016x}`).
    pub handles: Vec<u64>,
    /// Unused on Linux.
    pub adapter_luid: u64,
}

/// Asynchronous player state events delivered to `video_host.rs`.
#[derive(Clone, Debug, PartialEq)]
pub enum PlayerEvent {
    /// Playback started or resumed.
    Playing,
    /// Playback paused.
    Paused,
    /// Reached end of stream.
    Ended,
    /// Frame dimensions changed mid-stream.
    Resized {
        /// New width.
        width: u32,
        /// New height.
        height: u32,
        /// New shared-memory ring handles.
        handles: Vec<u64>,
    },
    /// Decoder or playback error.
    Error(String),
}

fn shm_name(handle: u64) -> CString {
    // Format is strictly ASCII without interior NUL bytes.
    let s = format!("/arke-vid-{handle:016x}");
    CString::new(s).unwrap_or_default()
}

/// Unlinks a shared-memory ring slot created by the video host.
pub fn close_shared_handle(handle: u64) {
    if handle == 0 {
        return;
    }
    let name = shm_name(handle);
    // SAFETY: `name` is a valid NUL-terminated C string.
    let _ = unsafe { libc::shm_unlink(name.as_ptr()) };
}

/// No-op on Linux (Windows `timeBeginPeriod(1)` equivalent).
pub const fn precise_timer() {}

// ───────────────────────── Shared-memory ring ─────────────────────────

struct ShmSlot {
    handle: u64,
    ptr: *mut u8,
    len: usize,
    unlink_on_drop: bool,
}

// SAFETY: `ShmSlot` owns an `mmap` mapping; concurrent slot writes/reads are coordinated by the
// ring's slot index protocol (3 slots).
unsafe impl Send for ShmSlot {}
// SAFETY: same as above.
unsafe impl Sync for ShmSlot {}

impl ShmSlot {
    fn create(len: usize) -> io::Result<Self> {
        let pid = u64::from(std::process::id());
        let seq = NEXT_SHM_SEQ.fetch_add(1, Ordering::Relaxed) & 0xffff_ffff;
        let handle = (pid << 32) | seq;
        let name = shm_name(handle);
        // SAFETY: `name` is a valid NUL-terminated POSIX shm name.
        let fd = unsafe {
            libc::shm_open(
                name.as_ptr(),
                libc::O_CREAT | libc::O_RDWR | libc::O_EXCL,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let off = libc::off_t::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
        // SAFETY: `fd` is an open writable shm file descriptor.
        if unsafe { libc::ftruncate(fd, off) } != 0 {
            let err = io::Error::last_os_error();
            // SAFETY: cleaning up `fd` and unlinking on error.
            unsafe {
                libc::close(fd);
                libc::shm_unlink(name.as_ptr());
            }
            return Err(err);
        }
        // SAFETY: mapping `len` bytes of the freshly sized `fd`.
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        // SAFETY: `fd` is no longer needed after `mmap`.
        unsafe { libc::close(fd) };
        if ptr == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            // SAFETY: unlinking failed shm segment.
            unsafe { libc::shm_unlink(name.as_ptr()) };
            return Err(err);
        }
        Ok(Self {
            handle,
            ptr: ptr.cast::<u8>(),
            len,
            unlink_on_drop: true,
        })
    }

    fn open_readonly(handle: u64, len: usize) -> io::Result<Self> {
        let name = shm_name(handle);
        // SAFETY: `name` is a valid NUL-terminated POSIX shm name.
        let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: read-only mapping of `len` bytes from `fd`.
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        // SAFETY: `fd` is no longer needed after `mmap`.
        unsafe { libc::close(fd) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            ptr: ptr.cast::<u8>(),
            len,
            unlink_on_drop: false,
        })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` is a valid writable `mmap` region of `self.len` bytes.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` is a valid readable `mmap` region of `self.len` bytes.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for ShmSlot {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            // SAFETY: `self.ptr` and `self.len` came from `mmap`.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
        }
        if self.unlink_on_drop {
            close_shared_handle(self.handle);
        }
    }
}

/// Read-only view of a video host's shared-memory frame ring, used on the UI side.
pub struct ShmRing {
    slots: Vec<ShmSlot>,
    width: u32,
    height: u32,
}

impl ShmRing {
    /// Opens all shared-memory slots for a ring of `width × height` BGRA frames.
    #[must_use]
    pub fn open(handles: &[u64], width: u32, height: u32) -> Option<Self> {
        let byte_len = usize::try_from(width)
            .ok()?
            .checked_mul(usize::try_from(height).ok()?)?
            .checked_mul(4)?;
        if byte_len == 0 || handles.is_empty() {
            return None;
        }
        let mut slots = Vec::with_capacity(handles.len());
        for &h in handles {
            slots.push(ShmSlot::open_readonly(h, byte_len).ok()?);
        }
        Some(Self {
            slots,
            width,
            height,
        })
    }

    /// Width of frames in this ring.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Height of frames in this ring.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Copies the BGRA pixels of slot `index` into a freshly allocated buffer.
    #[must_use]
    pub fn read_slot(&self, index: usize) -> Option<Vec<u8>> {
        let slot = self.slots.get(index)?;
        Some(slot.as_slice().to_vec())
    }
}

// ───────────────────────── PulseAudio simple FFI ─────────────────────────

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

struct PulseSimpleLib {
    _handle: *mut c_void,
    pa_simple_new: unsafe extern "C" fn(
        server: *const c_char,
        name: *const c_char,
        dir: c_int,
        dev: *const c_char,
        stream_name: *const c_char,
        ss: *const PaSampleSpec,
        map: *const c_void,
        attr: *const c_void,
        error: *mut c_int,
    ) -> *mut c_void,
    pa_simple_write:
        unsafe extern "C" fn(s: *mut c_void, data: *const c_void, bytes: usize, error: *mut c_int) -> c_int,
    pa_simple_free: unsafe extern "C" fn(s: *mut c_void),
}

// SAFETY: immutable function pointers loaded from a process-lifetime `dlopen` handle.
unsafe impl Send for PulseSimpleLib {}
// SAFETY: same as above.
unsafe impl Sync for PulseSimpleLib {}

impl PulseSimpleLib {
    fn load() -> Option<&'static Self> {
        static LIB: OnceLock<Option<PulseSimpleLib>> = OnceLock::new();
        LIB.get_or_init(Self::try_load).as_ref()
    }

    fn try_load() -> Option<Self> {
        let mut handle = ptr::null_mut();
        for soname in [c"libpulse-simple.so.0", c"libpulse-simple.so"] {
            // SAFETY: static NUL-terminated library name.
            handle = unsafe { libc::dlopen(soname.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            return None;
        }
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let cname = concat!($name, "\0");
                // SAFETY: `handle` is valid and `cname` is NUL-terminated.
                let p = unsafe { libc::dlsym(handle, cname.as_ptr().cast()) };
                if p.is_null() {
                    // SAFETY: releasing handle on lookup failure.
                    unsafe { libc::dlclose(handle) };
                    return None;
                }
                // SAFETY: signature matches `/usr/include/pulse/simple.h`.
                unsafe { std::mem::transmute::<*mut c_void, $ty>(p) }
            }};
        }
        Some(Self {
            _handle: handle,
            pa_simple_new: sym!(
                "pa_simple_new",
                unsafe extern "C" fn(
                    *const c_char,
                    *const c_char,
                    c_int,
                    *const c_char,
                    *const c_char,
                    *const PaSampleSpec,
                    *const c_void,
                    *const c_void,
                    *mut c_int,
                ) -> *mut c_void
            ),
            pa_simple_write: sym!(
                "pa_simple_write",
                unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int
            ),
            pa_simple_free: sym!("pa_simple_free", unsafe extern "C" fn(*mut c_void)),
        })
    }
}

struct PulseStream {
    lib: &'static PulseSimpleLib,
    raw: *mut c_void,
}

impl PulseStream {
    fn open() -> Option<Self> {
        let lib = PulseSimpleLib::load()?;
        let spec = PaSampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: AUDIO_RATE,
            channels: AUDIO_CHANNELS,
        };
        let mut err: c_int = 0;
        // SAFETY: arguments match `pa_simple_new` contract; static C strings stay alive.
        let raw = unsafe {
            (lib.pa_simple_new)(
                ptr::null(),
                c"Arke".as_ptr(),
                PA_STREAM_PLAYBACK,
                ptr::null(),
                c"Quick Look".as_ptr(),
                &raw const spec,
                ptr::null(),
                ptr::null(),
                &raw mut err,
            )
        };
        if raw.is_null() {
            return None;
        }
        Some(Self { lib, raw })
    }

    fn write(&mut self, bytes: &[u8]) -> bool {
        let mut err: c_int = 0;
        // SAFETY: `self.raw` is a valid `pa_simple*` and `bytes` is readable.
        unsafe { (self.lib.pa_simple_write)(self.raw, bytes.as_ptr().cast(), bytes.len(), &raw mut err) == 0 }
    }
}

impl Drop for PulseStream {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` was returned by `pa_simple_new`.
            unsafe { (self.lib.pa_simple_free)(self.raw) };
        }
    }
}

// ───────────────────────── Probing & geometry ─────────────────────────

struct ProbeInfo {
    width: u32,
    height: u32,
    fps: f64,
    duration: Option<f64>,
    has_audio: bool,
}

fn parse_rate(raw: &str) -> Option<f64> {
    let (num, den) = raw.split_once('/')?;
    let n: f64 = num.parse().ok()?;
    let d: f64 = den.parse().ok()?;
    if d > 0. && n > 0. {
        Some((n / d).clamp(1., 120.))
    } else {
        None
    }
}

fn fit_dimensions(orig_w: u32, orig_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let cap_w = max_w.clamp(64, MAX_VIDEO_W);
    let cap_h = max_h.clamp(64, MAX_VIDEO_H);
    let scale = (f64::from(cap_w) / f64::from(orig_w.max(1)))
        .min(f64::from(cap_h) / f64::from(orig_h.max(1)))
        .min(1.0);
    let even = |v: f64| ((v.round() as u32).max(2) & !1).max(2);
    (even(f64::from(orig_w) * scale), even(f64::from(orig_h) * scale))
}

fn probe_video(path: &Path, max_w: u32, max_h: u32) -> io::Result<ProbeInfo> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err(io::Error::other("ffprobe could not read video"));
    }
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let mut orig_w: Option<u32> = None;
    let mut orig_h: Option<u32> = None;
    let mut rotated = false;
    let mut fps = 30.0;
    let mut has_audio = false;
    let mut stream_duration: Option<f64> = None;

    if let Some(streams) = json.get("streams").and_then(serde_json::Value::as_array) {
        for s in streams {
            let kind = s
                .get("codec_type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if kind == "audio" {
                has_audio = true;
            } else if kind == "video" && orig_w.is_none() {
                let disp_attached = s
                    .get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(serde_json::Value::as_i64)
                    == Some(1);
                if disp_attached {
                    continue;
                }
                let w = s
                    .get("width")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0);
                let h = s
                    .get("height")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0);
                if let (Some(w), Some(h)) = (w, h) {
                    orig_w = Some(w);
                    orig_h = Some(h);
                    if let Some(rate) = s
                        .get("avg_frame_rate")
                        .and_then(serde_json::Value::as_str)
                        .and_then(parse_rate)
                        .or_else(|| {
                            s.get("r_frame_rate")
                                .and_then(serde_json::Value::as_str)
                                .and_then(parse_rate)
                        })
                    {
                        fps = rate;
                    }
                    if let Some(side) = s.get("side_data_list").and_then(serde_json::Value::as_array) {
                        for item in side {
                            if let Some(rot) = item.get("rotation").and_then(serde_json::Value::as_i64) {
                                let abs = rot.abs() % 360;
                                if abs == 90 || abs == 270 {
                                    rotated = true;
                                }
                            }
                        }
                    }
                    stream_duration = s
                        .get("duration")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|d| d.parse::<f64>().ok())
                        .filter(|d| d.is_finite() && *d > 0.);
                }
            }
        }
    }

    let (Some(raw_w), Some(raw_h)) = (orig_w, orig_h) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no playable video stream",
        ));
    };
    let (eff_w, eff_h) = if rotated {
        (raw_h, raw_w)
    } else {
        (raw_w, raw_h)
    };
    let (width, height) = fit_dimensions(eff_w, eff_h, max_w, max_h);
    let duration = json
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(serde_json::Value::as_str)
        .and_then(|d| d.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.)
        .or(stream_duration);

    Ok(ProbeInfo {
        width,
        height,
        fps,
        duration,
        has_audio,
    })
}

// ───────────────────────── Player ─────────────────────────

struct SharedState {
    playing: bool,
    base_pts: f64,
    started_at: Option<Instant>,
    last_pts: f64,
    seek_seq: u64,
    latest_frame: Option<(usize, f64)>,
    events: Vec<PlayerEvent>,
    video_pid: Option<u32>,
    audio_pid: Option<u32>,
}

impl SharedState {
    fn current_pts(&self) -> f64 {
        if self.playing
            && let Some(started) = self.started_at
        {
            self.base_pts + started.elapsed().as_secs_f64()
        } else {
            self.last_pts
        }
    }
}

struct Control {
    state: Mutex<SharedState>,
    wake: Condvar,
    volume_bits: AtomicU64,
    muted: AtomicBool,
    closed: AtomicBool,
}

fn kill_pid(pid: Option<u32>) {
    if let Some(pid) = pid
        && let Ok(p) = i32::try_from(pid)
    {
        // SAFETY: sending SIGKILL to a child `ffmpeg` process we spawned.
        let _ = unsafe { libc::kill(p, libc::SIGKILL) };
    }
}

fn spawn_video_ffmpeg(path: &Path, seek_sec: f64, w: u32, h: u32) -> io::Result<Child> {
    let filter = format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2"
    );
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error"]);
    if seek_sec > 0.05 {
        cmd.args(["-ss", &format!("{seek_sec:.3}")]);
    }
    cmd.arg("-i")
        .arg(path)
        .args(["-an", "-sn", "-dn", "-vf", &filter, "-pix_fmt", "bgra", "-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

fn spawn_audio_ffmpeg(path: &Path, seek_sec: f64) -> io::Result<Child> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error"]);
    if seek_sec > 0.05 {
        cmd.args(["-ss", &format!("{seek_sec:.3}")]);
    }
    cmd.arg("-i")
        .arg(path)
        .args([
            "-vn",
            "-sn",
            "-dn",
            "-ac",
            "2",
            "-ar",
            "48000",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

fn run_video_worker(
    path: PathBuf,
    width: u32,
    height: u32,
    fps: f64,
    duration: Option<f64>,
    mut slots: Vec<ShmSlot>,
    ctrl: Arc<Control>,
) {
    let frame_bytes = (width as usize) * (height as usize) * 4;
    let mut frame_buf = vec![0u8; frame_bytes];
    let mut slot_idx = 0usize;
    let mut last_seq = u64::MAX;

    loop {
        if ctrl.closed.load(Ordering::Acquire) {
            break;
        }
        let (seq, start_pts) = {
            let mut st = ctrl.state.lock();
            while !ctrl.closed.load(Ordering::Acquire) && st.seek_seq == last_seq && !st.playing {
                ctrl.wake.wait(&mut st);
            }
            if ctrl.closed.load(Ordering::Acquire) {
                break;
            }
            (st.seek_seq, st.base_pts)
        };
        last_seq = seq;

        let Ok(mut child) = spawn_video_ffmpeg(&path, start_pts, width, height) else {
            ctrl.state
                .lock()
                .events
                .push(PlayerEvent::Error("failed to start ffmpeg".to_owned()));
            break;
        };
        ctrl.state.lock().video_pid = Some(child.id());

        let mut stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        };

        let mut frame_num = 0u64;
        let mut eof = false;

        loop {
            if ctrl.closed.load(Ordering::Acquire) {
                break;
            }
            if stdout.read_exact(&mut frame_buf).is_err() {
                eof = true;
                break;
            }

            let frame_pts = start_pts + (frame_num as f64) / fps;
            let frame_pts = duration.map_or(frame_pts, |d| frame_pts.min(d));

            // First frame after open/seek is published immediately even while paused; subsequent
            // frames pace against the playback clock and wait while paused.
            if frame_num > 0 {
                let mut st = ctrl.state.lock();
                loop {
                    if ctrl.closed.load(Ordering::Acquire) || st.seek_seq != seq {
                        break;
                    }
                    if !st.playing {
                        ctrl.wake.wait(&mut st);
                        continue;
                    }
                    let now_pts = st.current_pts();
                    let ahead = frame_pts - now_pts;
                    if ahead <= 0.002 {
                        break;
                    }
                    let wait = Duration::from_secs_f64(ahead.min(0.05));
                    ctrl.wake.wait_for(&mut st, wait);
                }
                if ctrl.closed.load(Ordering::Acquire) || st.seek_seq != seq {
                    break;
                }
            }

            if ctrl.closed.load(Ordering::Acquire) {
                break;
            }
            let write_slot = slot_idx % slots.len();
            slots[write_slot].as_mut_slice().copy_from_slice(&frame_buf);
            slot_idx = slot_idx.wrapping_add(1);

            {
                let mut st = ctrl.state.lock();
                if st.seek_seq != seq {
                    break;
                }
                st.last_pts = frame_pts;
                st.latest_frame = Some((write_slot, frame_pts));
            }
            frame_num += 1;
        }

        let _ = child.kill();
        let _ = child.wait();
        {
            let mut st = ctrl.state.lock();
            st.video_pid = None;
            if eof && !ctrl.closed.load(Ordering::Acquire) && st.seek_seq == seq {
                st.playing = false;
                st.started_at = None;
                if let Some(d) = duration {
                    st.base_pts = d;
                    st.last_pts = d;
                }
                st.events.push(PlayerEvent::Ended);
                ctrl.wake.notify_all();
            }
        }
    }
}

fn run_audio_worker(path: PathBuf, ctrl: Arc<Control>) {
    let mut pcm = vec![0u8; AUDIO_CHUNK_BYTES];

    loop {
        let (seq, start_pts) = {
            let mut st = ctrl.state.lock();
            while !ctrl.closed.load(Ordering::Acquire) && !st.playing {
                ctrl.wake.wait(&mut st);
            }
            if ctrl.closed.load(Ordering::Acquire) {
                break;
            }
            (st.seek_seq, st.current_pts())
        };

        let Some(mut stream) = PulseStream::open() else {
            // Audio server unavailable; keep silent video playing without failing.
            let mut st = ctrl.state.lock();
            while !ctrl.closed.load(Ordering::Acquire) && st.playing && st.seek_seq == seq {
                ctrl.wake.wait(&mut st);
            }
            continue;
        };

        let Ok(mut child) = spawn_audio_ffmpeg(&path, start_pts) else {
            break;
        };
        ctrl.state.lock().audio_pid = Some(child.id());

        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            break;
        };

        loop {
            if ctrl.closed.load(Ordering::Acquire) {
                break;
            }
            {
                let st = ctrl.state.lock();
                if !st.playing || st.seek_seq != seq {
                    break;
                }
            }
            let n = match stdout.read(&mut pcm) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let even_n = n & !1;
            if even_n == 0 {
                continue;
            }
            let muted = ctrl.muted.load(Ordering::Relaxed);
            let vol = if muted {
                0.0
            } else {
                f64::from_bits(ctrl.volume_bits.load(Ordering::Relaxed)).clamp(0., 1.)
            };
            if muted || (vol - 1.0).abs() > 1e-3 {
                for chunk in pcm[..even_n].chunks_exact_mut(2) {
                    let s = i16::from_le_bytes([chunk[0], chunk[1]]);
                    let scaled = (f64::from(s) * vol).round().clamp(-32768., 32767.) as i16;
                    let bytes = scaled.to_le_bytes();
                    chunk[0] = bytes[0];
                    chunk[1] = bytes[1];
                }
            }
            if !stream.write(&pcm[..even_n]) {
                break;
            }
        }

        let _ = child.kill();
        let _ = child.wait();
        ctrl.state.lock().audio_pid = None;
        drop(stream);

        // Wait for a state change (seek or resume) if audio reached EOF while video finishes.
        let mut st = ctrl.state.lock();
        if !ctrl.closed.load(Ordering::Acquire) && st.playing && st.seek_seq == seq {
            ctrl.wake.wait(&mut st);
        }
    }
}

/// Active Linux video player instance driven by `video_host.rs`.
pub struct Player {
    ctrl: Arc<Control>,
    duration: Option<f64>,
    video_thread: Option<std::thread::JoinHandle<()>>,
    audio_thread: Option<std::thread::JoinHandle<()>>,
}

impl Player {
    /// Probes `request.path`, creates a 3-slot shared-memory BGRA ring, and starts decoding.
    pub fn open(request: &OpenRequest<'_>) -> io::Result<(Self, Opened)> {
        let info = probe_video(request.path, request.max_width, request.max_height)?;
        let byte_len = (info.width as usize)
            .checked_mul(info.height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "frame size overflow"))?;

        let mut slots = Vec::with_capacity(RING_SLOTS);
        for _ in 0..RING_SLOTS {
            slots.push(ShmSlot::create(byte_len)?);
        }
        let handles: Vec<u64> = slots.iter().map(|s| s.handle).collect();

        let ctrl = Arc::new(Control {
            state: Mutex::new(SharedState {
                playing: false,
                base_pts: 0.,
                started_at: None,
                last_pts: 0.,
                seek_seq: 0,
                latest_frame: None,
                events: Vec::new(),
                video_pid: None,
                audio_pid: None,
            }),
            wake: Condvar::new(),
            volume_bits: AtomicU64::new(1.0_f64.to_bits()),
            muted: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        });

        let v_ctrl = Arc::clone(&ctrl);
        let v_path = request.path.to_path_buf();
        let video_thread = std::thread::Builder::new()
            .name("arke-video-dec".into())
            .spawn(move || {
                run_video_worker(
                    v_path,
                    info.width,
                    info.height,
                    info.fps,
                    info.duration,
                    slots,
                    v_ctrl,
                );
            })?;

        let audio_thread = if info.has_audio {
            let a_ctrl = Arc::clone(&ctrl);
            let a_path = request.path.to_path_buf();
            std::thread::Builder::new()
                .name("arke-audio-dec".into())
                .spawn(move || run_audio_worker(a_path, a_ctrl))
                .ok()
        } else {
            None
        };

        let opened = Opened {
            width: info.width,
            height: info.height,
            duration: info.duration,
            has_audio: info.has_audio,
            handles,
            adapter_luid: 0,
        };
        Ok((
            Self {
                ctrl,
                duration: info.duration,
                video_thread: Some(video_thread),
                audio_thread,
            },
            opened,
        ))
    }

    /// Starts or resumes playback.
    pub fn play(&self) {
        let mut st = self.ctrl.state.lock();
        if st.playing {
            return;
        }
        // Playing again after reaching the end restarts from 0.
        if let Some(d) = self.duration
            && st.last_pts >= (d - 0.15).max(0.)
            && d > 0.2
        {
            st.base_pts = 0.;
            st.last_pts = 0.;
            st.seek_seq = st.seek_seq.wrapping_add(1);
            kill_pid(st.video_pid);
            kill_pid(st.audio_pid);
        } else {
            st.base_pts = st.last_pts;
        }
        st.playing = true;
        st.started_at = Some(Instant::now());
        st.events.push(PlayerEvent::Playing);
        self.ctrl.wake.notify_all();
    }

    /// Pauses playback.
    pub fn pause(&self) {
        let mut st = self.ctrl.state.lock();
        if !st.playing {
            return;
        }
        let now_pts = st.current_pts();
        st.playing = false;
        st.started_at = None;
        st.base_pts = now_pts;
        st.last_pts = now_pts;
        kill_pid(st.audio_pid);
        st.events.push(PlayerEvent::Paused);
        self.ctrl.wake.notify_all();
    }

    /// Seeks to `seconds`.
    pub fn seek(&self, seconds: f64) {
        let mut st = self.ctrl.state.lock();
        let clamped = seconds.max(0.);
        let target = self.duration.map_or(clamped, |d| clamped.min(d));
        st.base_pts = target;
        st.last_pts = target;
        if st.playing {
            st.started_at = Some(Instant::now());
        }
        st.seek_seq = st.seek_seq.wrapping_add(1);
        kill_pid(st.video_pid);
        kill_pid(st.audio_pid);
        self.ctrl.wake.notify_all();
    }

    /// Sets volume (0.0 to 1.0).
    pub fn set_volume(&self, level: f64) {
        self.ctrl
            .volume_bits
            .store(level.clamp(0., 1.).to_bits(), Ordering::Relaxed);
    }

    /// Sets mute flag.
    pub fn set_muted(&self, muted: bool) {
        self.ctrl.muted.store(muted, Ordering::Relaxed);
    }

    /// Whether playback is currently running.
    #[must_use]
    pub fn playing(&self) -> bool {
        self.ctrl.state.lock().playing
    }

    /// Current playback position in seconds.
    #[must_use]
    pub fn position(&self) -> f64 {
        let pos = self.ctrl.state.lock().current_pts();
        self.duration.map_or(pos, |d| pos.min(d))
    }

    /// Drains queued state events.
    pub fn events(&mut self) -> Vec<PlayerEvent> {
        std::mem::take(&mut self.ctrl.state.lock().events)
    }

    /// Returns the newest decoded ring slot and its timestamp, if a new frame arrived.
    pub fn tick(&mut self) -> Option<(usize, f64)> {
        self.ctrl.state.lock().latest_frame.take()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.ctrl.closed.store(true, Ordering::Release);
        {
            let st = self.ctrl.state.lock();
            kill_pid(st.video_pid);
            kill_pid(st.audio_pid);
        }
        self.ctrl.wake.notify_all();
        if let Some(t) = self.video_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.audio_thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_ring_round_trips_bgra_frame() {
        let mut slot = ShmSlot::create(4 * 4 * 4).expect("create shm slot");
        slot.as_mut_slice().fill(0x5a);
        let ring = ShmRing::open(&[slot.handle], 4, 4).expect("open shm ring");
        assert_eq!(ring.width(), 4);
        assert_eq!(ring.height(), 4);
        let data = ring.read_slot(0).expect("read slot");
        assert_eq!(data.len(), 64);
        assert!(data.iter().all(|&b| b == 0x5a));
        drop(ring);
        drop(slot);
    }

    #[test]
    fn dimensions_preserve_aspect_and_stay_even() {
        assert_eq!(fit_dimensions(3840, 2160, 1280, 720), (1280, 720));
        assert_eq!(fit_dimensions(640, 360, 1920, 1080), (640, 360));
        assert_eq!(fit_dimensions(1080, 1920, 1920, 1080), (608, 1080));
    }
}
