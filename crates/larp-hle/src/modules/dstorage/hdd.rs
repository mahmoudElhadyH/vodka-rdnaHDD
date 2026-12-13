//! HDD-aware DirectStorage reads, adapted from Victory-Hydra's C-LOOK arbiter
//! and bounded 256 KiB read-ahead cache. This module is deliberately isolated:
//! HDDs are detected from the backing volume's seek-penalty property; SSDs keep
//! the stock read path. LARP_DSTORAGE_HDD=soft/full enables optional modes, 1 forces scheduling, 0 disables.
//!
//! The cache is bounded to 4 MiB (16 x 256 KiB),
//! allocated lazily, keyed by the lifetime-stable DirectStorage file object and
//! aligned to 4 KiB. Requests larger than 128 KiB bypass read-ahead.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const SLOTS: usize = 16;
const BLOCK: usize = 256 * 1024;
const MAX_REQUEST: usize = 128 * 1024;
const PREEMPT: usize = 512 * 1024;
const ALIGN: u64 = !4095;

/// Classifies the archive path into HDD scheduling bands: 0 background media,
/// 2 urgent world/collision data, 1 normal assets. Conservative by design.
pub(crate) fn classify_path(path: &str) -> u8 {
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit(['\\', '/']).next().unwrap_or("");

    // Audio/video and cinematic streams are background. Animation is not:
    // vehicle and world animation data is needed for active gameplay.
    if ["audio.rpf", "movies.rpf", "speech.rpf", "radio.rpf"].contains(&file)
        || file.starts_with("sfx")
        || file.starts_with("cutscene")
        || lower.contains("\\audio\\")
        || lower.contains("/audio/")
        || lower.contains("\\movies\\")
        || lower.contains("/movies/")
        || lower.contains("\\cutscene\\")
        || lower.contains("/cutscene/")
    {
        return 0;
    }

    // Core world metadata and collision/navmesh/road resources preempt
    // texture and media traffic, even inside a single DirectStorage queue.
    if [
        "levels.rpf",
        "navmeshes.rpf",
        "data.rpf",
        "packs.rpf",
        "script.rpf",
        "common.rpf",
    ]
    .contains(&file)
        || file.ends_with("_script.rpf")
        || [".ymap", ".ytyp", ".ydr", ".ybn", ".ybd", ".ynv", ".ynd"]
            .iter()
            .any(|extension| file.ends_with(extension))
        || file.starts_with("col_")
        || file.contains("_col_")
        || file.contains("_col.")
        || lower.contains("collision")
        || lower.contains("bounds")
        || lower.contains("physics")
        || lower.contains("navmesh")
        || lower.contains("\\roads\\")
        || lower.contains("/roads/")
        || file.ends_with(".ybn")
        || file.ends_with(".ybd")
        || file.ends_with(".ynv")
        || file.ends_with(".ynd")
    {
        return 2;
    }

    // .ttpf texture databases, anim.rpf and ordinary assets stay normal.
    1
}

#[derive(Clone, Copy)]
enum Mode {
    Auto,
    Soft,
    Force,
    Full,
    Off,
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        match std::env::var("LARP_DSTORAGE_HDD")
            .ok()
            .as_deref()
            .map(str::trim)
        {
            Some("0" | "off" | "false") => Mode::Off,
            Some("soft") => Mode::Soft,
            Some("full") => Mode::Full,
            Some("1" | "on" | "true" | "force") => Mode::Force,
            _ => Mode::Auto,
        }
    })
}

/// Selects HDD behavior: auto detects, soft adds background throttling, full
/// adds Direct I/O/raw cache/stream-distance bias, 1 forces scheduling, and 0 disables it.
pub(crate) fn file_is_hdd(file: &std::fs::File) -> Option<bool> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    let mut buf = vec![0u16; 512];
    // SAFETY: valid open file handle and writable UTF-16 buffer.
    let len = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
    } as usize;
    if len == 0 {
        return None;
    }
    if len >= buf.len() {
        buf.resize(len + 1, 0);
        // SAFETY: resized buffer fits the returned path and NUL.
        let len = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
        } as usize;
        if len == 0 || len >= buf.len() {
            return None;
        }
        buf.truncate(len);
    } else {
        buf.truncate(len);
    }
    let path = std::path::PathBuf::from(OsString::from_wide(&buf));
    drive_is_hdd(&path)
}

fn drive_is_hdd(path: &std::path::Path) -> Option<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    let s = path.to_string_lossy();
    let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let bytes = trimmed.as_bytes();
    if bytes.len() < 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    let volume = format!(r"\\.\{}:", (bytes[0] as char).to_ascii_uppercase());
    let wide: Vec<u16> = std::ffi::OsStr::new(&volume)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: opening the volume with zero desired access requires no elevation.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut query = [0u8; 12];
    query[..4].copy_from_slice(&7u32.to_le_bytes());
    let mut out = [0u8; 12];
    let mut returned = 0u32;
    // SAFETY: IOCTL_STORAGE_QUERY_PROPERTY, valid volume handle and 12-byte buffers.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            0x002D_1400,
            query.as_ptr().cast(),
            12,
            out.as_mut_ptr().cast(),
            12,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    // SAFETY: handle was opened above.
    unsafe { CloseHandle(handle) };
    if ok == 0 || returned < 9 {
        return None;
    }
    let size = u32::from_le_bytes(out[4..8].try_into().ok()?);
    (size >= 9).then_some(out[8] != 0)
}

pub(crate) fn enabled(is_hdd: bool) -> bool {
    let on = match mode() {
        Mode::Auto | Mode::Soft | Mode::Full => is_hdd,
        Mode::Force => true,
        Mode::Off => false,
    };
    if on {
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                "dstorage: HDD C-LOOK arbitration and bounded read-ahead enabled (LARP_DSTORAGE_HDD=auto/soft/1/full)"
            );
        }
    }
    on
}

/// Direct I/O is used only for detected HDDs. A failed open or read falls
/// back to the ordinary buffered handle for that file.
pub(crate) fn direct_io_enabled(is_hdd: bool) -> bool {
    if !is_hdd || !enabled(is_hdd) {
        return false;
    }
    match std::env::var("LARP_DSTORAGE_DIRECT_IO")
        .ok()
        .as_deref()
        .map(str::trim)
    {
        Some("0" | "off" | "false") => false,
        Some("1" | "on" | "true") => true,
        _ => matches!(mode(), Mode::Full),
    }
}

/// Enables persistent raw-read caching through the existing bounded store.
/// It is active only when the configured cache directory is confirmed on SSD.
pub(crate) fn raw_cache_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if !CACHE_ON_SSD.load(Ordering::Acquire) {
            return false;
        }
        match std::env::var("LARP_DSTORAGE_RAW_CACHE")
            .ok()
            .as_deref()
            .map(str::trim)
        {
            Some("0" | "off" | "false") => false,
            Some("1" | "on" | "true") => true,
            _ => matches!(mode(), Mode::Full),
        }
    })
}

static CACHE_ON_SSD: AtomicBool = AtomicBool::new(false);

/// The persistent raw cache is only useful when its backing volume is an SSD.
pub(crate) fn cache_dir_is_ssd(path: &std::path::Path) -> Option<bool> {
    let path = std::fs::canonicalize(path).ok()?;
    drive_is_hdd(&path).map(|is_hdd| !is_hdd)
}

pub(crate) fn set_cache_dir_ssd(is_ssd: bool) {
    CACHE_ON_SSD.store(is_ssd, Ordering::Release);
}

pub(crate) fn use_stream_motion(
    motion: usize,
    stream_dist: usize,
    pool_used: usize,
    pool_budget: usize,
    pool_pressure: usize,
) {
    STREAM_MOTION.store(motion, Ordering::Release);
    STREAM_DIST.store(stream_dist, Ordering::Release);
    STREAM_POOL_USED.store(pool_used, Ordering::Release);
    STREAM_POOL_BUDGET.store(pool_budget, Ordering::Release);
    STREAM_POOL_PRESSURE.store(pool_pressure, Ordering::Release);
}

static STREAM_MOTION: AtomicUsize = AtomicUsize::new(0);
static STREAM_DIST: AtomicUsize = AtomicUsize::new(0);
static STREAM_POOL_USED: AtomicUsize = AtomicUsize::new(0);
static STREAM_POOL_BUDGET: AtomicUsize = AtomicUsize::new(0);
static STREAM_POOL_PRESSURE: AtomicUsize = AtomicUsize::new(0);
static STREAM_DIST_STOCK_READY: AtomicBool = AtomicBool::new(false);
static STREAM_DIST_STOCK_BITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn stream_pool_sample() -> Option<(u64, u64, bool)> {
    let used_at = STREAM_POOL_USED.load(Ordering::Acquire);
    let budget_at = STREAM_POOL_BUDGET.load(Ordering::Acquire);
    let pressure_at = STREAM_POOL_PRESSURE.load(Ordering::Acquire);
    if used_at == 0 || budget_at == 0 || pressure_at == 0 {
        return None;
    }
    // SAFETY: all three addresses are globals from the hash-verified title table.
    let (used, budget, pressure) = unsafe {
        (
            (used_at as *const u64).read_volatile(),
            (budget_at as *const u64).read_volatile(),
            (pressure_at as *const u8).read_volatile(),
        )
    };
    Some((used, budget, pressure != 0))
}

fn stream_headroom_green() -> bool {
    stream_pool_sample().is_some_and(|(used, budget, pressure)| {
        !pressure && budget != 0 && used.saturating_mul(5) < budget.saturating_mul(4)
    })
}

fn stream_prefetch_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_CAMERA_VELOCITY_PREFETCH")
            .or_else(|_| std::env::var("LARP_STREAM_PREFETCH"))
            .ok()
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "on" | "true" | "yes"
                )
            })
            .unwrap_or_else(|| matches!(mode(), Mode::Full))
    })
}

/// Hydra's camera-velocity lookahead curve: only expand when memory headroom
/// is green and the title reports at least 8 m/s; cap the target at 55 m.
fn stream_distance_bias(speed_mps: f32, headroom_tier: u8, stock_dist: f32) -> f32 {
    if headroom_tier < 2 || !speed_mps.is_finite() || speed_mps < 8.0 {
        return stock_dist;
    }
    let t = ((speed_mps - 8.0) / 30.0).clamp(0.0, 1.0);
    let target_max = stock_dist.max(55.0);
    stock_dist + (target_max - stock_dist) * t
}

/// Adjusts the game's own texture-streaming distance rather than guessing
/// archive offsets. The executable hash table supplies every address.
fn update_stream_distance() {
    let address = STREAM_DIST.load(Ordering::Acquire);
    if address == 0 {
        return;
    }
    if !STREAM_DIST_STOCK_READY.load(Ordering::Acquire) {
        // SAFETY: the pointer is an RVA from the hash-verified executable table.
        let stock = unsafe { (address as *const f32).read_volatile() };
        if !stock.is_finite() || stock <= 0.0 {
            return;
        }
        STREAM_DIST_STOCK_BITS.store(stock.to_bits(), Ordering::Relaxed);
        STREAM_DIST_STOCK_READY.store(true, Ordering::Release);
    }
    let stock = f32::from_bits(STREAM_DIST_STOCK_BITS.load(Ordering::Acquire));
    if !stream_prefetch_enabled() {
        // SAFETY: the same verified game global; restore the captured stock value.
        unsafe { (address as *mut f32).write_volatile(stock) };
        return;
    }
    let Some((used, budget, pressure)) = stream_pool_sample() else {
        // Missing title pool counters fail closed: restore the stock distance.
        // SAFETY: the address is the hash-verified g_TexStreamDist global.
        unsafe { (address as *mut f32).write_volatile(stock) };
        return;
    };
    let tier =
        if pressure != 0 || budget == 0 || used.saturating_mul(10) >= budget.saturating_mul(9) {
            0
        } else if used.saturating_mul(10) >= budget.saturating_mul(8) {
            1
        } else {
            2
        };
    let biased = stream_distance_bias(camera_speed_mps(), tier, stock);
    // SAFETY: the pointer is the verified g_TexStreamDist float global.
    unsafe { (address as *mut f32).write_volatile(biased) };
}

/// Reads the title's verified stream-motion speed (+0x10) when the build table
/// has supplied its global. A missing or invalid sample safely means "slow".
fn camera_speed_mps() -> f32 {
    let address = STREAM_MOTION.load(Ordering::Acquire);
    if address == 0 {
        return 0.0;
    }
    // SAFETY: the address comes from the hash-verified title table and points
    // to the live stream-motion structure in the mapped executable's data.
    let speed = unsafe { ((address + 0x10) as *const f32).read_volatile() };
    if speed.is_finite() && speed >= 0.0 {
        speed.min(500.0)
    } else {
        0.0
    }
}

fn soft_throttle_enabled() -> bool {
    matches!(mode(), Mode::Soft | Mode::Full)
}

/// Soft mode limits low-priority disk traffic to an 8 MiB / 50 ms window
/// while the camera is moving quickly. Urgent collision/world reads bypass it.
struct Throttle {
    started: Instant,
    bytes: [u64; 2],
}

static THROTTLE: OnceLock<(Mutex<Throttle>, Condvar)> = OnceLock::new();

fn throttle(class: u8, bytes: usize) {
    if class >= 2 || !soft_throttle_enabled() || camera_speed_mps() < 8.0 {
        return;
    }
    const WINDOW: Duration = Duration::from_millis(50);
    const CAPS: [u64; 2] = [8 << 20, 2 << 20];
    let (lock, wake) = THROTTLE.get_or_init(|| {
        (
            Mutex::new(Throttle {
                started: Instant::now(),
                bytes: [0; 2],
            }),
            Condvar::new(),
        )
    });
    let lane = usize::from(class == 0);
    let ask = bytes as u64;
    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let elapsed = state.started.elapsed();
        if elapsed >= WINDOW {
            state.started = Instant::now();
            state.bytes = [0; 2];
        }
        if state.bytes[lane].saturating_add(ask) <= CAPS[lane] {
            state.bytes[lane] += ask;
            return;
        }
        let remaining = WINDOW.saturating_sub(state.started.elapsed());
        let (next, _) = wake
            .wait_timeout(state, remaining.max(Duration::from_millis(1)))
            .unwrap_or_else(|e| e.into_inner());
        state = next;
    }
}

#[derive(Clone, Copy)]
struct Waiter {
    class: u8,
    file: u64,
    offset: u64,
    id: u64,
}

struct State {
    busy: bool,
    granted: Option<u64>,
    next: u64,
    active_file: u64,
    head: u64,
    waiters: Vec<Waiter>,
}

impl State {
    const fn new() -> Self {
        Self {
            busy: false,
            granted: None,
            next: 1,
            active_file: 0,
            head: 0,
            waiters: Vec::new(),
        }
    }

    fn key(&self, w: &Waiter) -> (std::cmp::Reverse<u8>, u8, u64, u64, u64) {
        let same = self.active_file != 0 && w.file == self.active_file;
        let (sweep, file) = if same && w.offset >= self.head {
            (0, 0)
        } else if same {
            (1, 0)
        } else {
            (2, w.file)
        };
        (std::cmp::Reverse(w.class), sweep, file, w.offset, w.id)
    }
}

struct Arbiter {
    state: Mutex<State>,
    wake: Condvar,
}
impl Arbiter {
    const fn new() -> Self {
        Self {
            state: Mutex::new(State::new()),
            wake: Condvar::new(),
        }
    }

    fn has_urgent_waiter(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiters
            .iter()
            .any(|waiter| waiter.class >= 2)
    }

    fn acquire(&self, class: u8, file: u64, offset: u64) -> Guard<'_> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.busy && s.granted.is_none() && s.waiters.is_empty() {
            s.busy = true;
            s.active_file = file;
            s.head = offset;
            return Guard(self);
        }
        let id = s.next;
        s.next = s.next.wrapping_add(1).max(1);
        s.waiters.push(Waiter {
            class,
            file,
            offset,
            id,
        });
        while s.granted != Some(id) {
            s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.granted = None;
        s.active_file = file;
        s.head = offset;
        Guard(self)
    }

    fn release(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.waiters.is_empty() {
            s.busy = false;
            s.granted = None;
        } else {
            let i = (0..s.waiters.len())
                .min_by_key(|&i| s.key(&s.waiters[i]))
                .unwrap_or(0);
            let w = s.waiters.swap_remove(i);
            s.granted = Some(w.id);
            self.wake.notify_all();
        }
    }
}
struct Guard<'a>(&'a Arbiter);
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}
static ARBITER: Arbiter = Arbiter::new();
static HDD_REQUEST_BYTES: AtomicU64 = AtomicU64::new(0);
static RAM_READ_AHEAD_HIT_BYTES: AtomicU64 = AtomicU64::new(0);
static PREDICTIVE_READ_BYTES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn report() {
    let requested = HDD_REQUEST_BYTES.swap(0, Ordering::Relaxed);
    let cached = RAM_READ_AHEAD_HIT_BYTES.swap(0, Ordering::Relaxed);
    let prefetched = PREDICTIVE_READ_BYTES.swap(0, Ordering::Relaxed);
    if requested + cached + prefetched == 0 {
        return;
    }
    tracing::debug!(
        requested_mb = requested as f64 / 1_000_000.0,
        ram_read_ahead_hit_mb = cached as f64 / 1_000_000.0,
        predictive_read_ahead_mb = prefetched as f64 / 1_000_000.0,
        camera_speed_mps = camera_speed_mps(),
        stream_pool_green = stream_headroom_green(),
        "dstorage HDD streaming telemetry"
    );
}

/// Serializes one bounded disk chunk. Higher classes win; equal classes use
/// a C-LOOK sweep on the active file to reduce HDD head seeks.
pub(crate) fn acquire(class: u8, file: u64, offset: u64) -> impl Drop {
    ARBITER.acquire(class.min(3), file, offset)
}

// A slot's buffer is exclusively accessed under CACHE. Store owned boxed slices
// separately to avoid self-referential slot state.
struct CacheSlot {
    file: u64,
    base: u64,
    len: usize,
    eof: bool,
    used: u64,
    data: Option<Box<[u8]>>,
}
impl CacheSlot {
    const fn empty() -> Self {
        Self {
            file: 0,
            base: 0,
            len: 0,
            eof: false,
            used: 0,
            data: None,
        }
    }
}

struct SequenceSlot {
    file: u64,
    last_end: u64,
    streak: u8,
    used: u64,
}

struct Cache {
    slots: [CacheSlot; SLOTS],
    sequences: Vec<SequenceSlot>,
    tick: u64,
}
impl Cache {
    const fn new() -> Self {
        Self {
            slots: [const { CacheSlot::empty() }; SLOTS],
            sequences: Vec::new(),
            tick: 0,
        }
    }

    fn observe_sequential(&mut self, file: u64, offset: u64, len: usize) -> bool {
        if file == 0 || len == 0 {
            return false;
        }
        let Some(end) = offset.checked_add(len as u64) else {
            return false;
        };
        self.tick = self.tick.wrapping_add(1);
        let Some(index) = self.sequences.iter().position(|slot| slot.file == file) else {
            let fresh = SequenceSlot {
                file,
                last_end: end,
                streak: 0,
                used: self.tick,
            };
            if self.sequences.len() < 32 {
                self.sequences.push(fresh);
            } else if let Some((index, _)) = self
                .sequences
                .iter()
                .enumerate()
                .min_by_key(|(_, slot)| slot.used)
            {
                self.sequences[index] = fresh;
            }
            return false;
        };
        let slot = &mut self.sequences[index];
        let adjacent = offset >= slot.last_end && offset.saturating_sub(slot.last_end) <= 32 * 1024;
        slot.streak = if adjacent {
            slot.streak.saturating_add(1)
        } else {
            0
        };
        slot.last_end = end;
        slot.used = self.tick;
        slot.streak >= 2
    }

    fn prefetch(
        &mut self,
        file: u64,
        base: u64,
        mut raw: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
        keep_on_ssd: impl FnOnce(&[u8]),
    ) -> std::io::Result<usize> {
        if file == 0
            || base.checked_add(BLOCK as u64).is_none()
            || self
                .slots
                .iter()
                .any(|slot| slot.file == file && slot.base == base && slot.len > 0)
        {
            return Ok(0);
        }
        let index = self
            .slots
            .iter()
            .position(|slot| slot.len == 0 && !slot.eof)
            .unwrap_or_else(|| {
                self.slots
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, slot)| slot.used)
                    .map_or(0, |(index, _)| index)
            });
        let slot = &mut self.slots[index];
        slot.file = 0;
        slot.len = 0;
        slot.eof = false;
        let data = slot
            .data
            .get_or_insert_with(|| vec![0; BLOCK].into_boxed_slice());
        let mut filled = 0;
        let mut eof = false;
        while filled < BLOCK {
            match raw(&mut data[filled..], base + filled as u64)? {
                0 => {
                    eof = true;
                    break;
                }
                n => filled += n,
            }
        }
        if filled == 0 {
            return Ok(0);
        }
        keep_on_ssd(&data[..filled]);
        self.tick = self.tick.wrapping_add(1);
        slot.file = file;
        slot.base = base;
        slot.len = filled;
        slot.eof = eof;
        slot.used = self.tick;
        PREDICTIVE_READ_BYTES.fetch_add(filled as u64, Ordering::Relaxed);
        Ok(filled)
    }

    fn cached(&mut self, file: u64, offset: u64, out: &mut [u8]) -> Option<usize> {
        if out.is_empty() {
            return Some(0);
        }
        let end = offset.checked_add(out.len() as u64)?;
        for s in &mut self.slots {
            if s.file != file || (s.len == 0 && !s.eof) || offset < s.base {
                continue;
            }
            let slot_end = s.base.saturating_add(s.len as u64);
            self.tick = self.tick.wrapping_add(1);
            s.used = self.tick;
            if end <= slot_end {
                let rel = (offset - s.base) as usize;
                out.copy_from_slice(&s.data.as_ref()?[rel..rel + out.len()]);
                RAM_READ_AHEAD_HIT_BYTES.fetch_add(out.len() as u64, Ordering::Relaxed);
                return Some(out.len());
            }
            if s.eof {
                if offset >= slot_end {
                    return Some(0);
                }
                let rel = (offset - s.base) as usize;
                let n = (s.len - rel).min(out.len());
                out[..n].copy_from_slice(&s.data.as_ref()?[rel..rel + n]);
                RAM_READ_AHEAD_HIT_BYTES.fetch_add(n as u64, Ordering::Relaxed);
                return Some(n);
            }
        }
        None
    }

    fn read(
        &mut self,
        file: u64,
        offset: u64,
        out: &mut [u8],
        mut raw: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
    ) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if file == 0 || out.len() > MAX_REQUEST || offset.checked_add(out.len() as u64).is_none() {
            return raw(out, offset);
        }
        if let Some(n) = self.cached(file, offset, out) {
            return Ok(n);
        }
        let base = offset & ALIGN;
        let rel = (offset - base) as usize;
        let index = self
            .slots
            .iter()
            .position(|s| s.file == file && s.base == base)
            .or_else(|| self.slots.iter().position(|s| s.len == 0 && !s.eof))
            .unwrap_or_else(|| {
                self.slots
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, s)| s.used)
                    .map_or(0, |(i, _)| i)
            });
        let s = &mut self.slots[index];
        s.file = 0;
        s.len = 0;
        s.eof = false;
        let data = s
            .data
            .get_or_insert_with(|| vec![0; BLOCK].into_boxed_slice());
        let mut filled = 0;
        let mut eof = false;
        while filled < BLOCK {
            match raw(&mut data[filled..], base + filled as u64)? {
                0 => {
                    eof = true;
                    break;
                }
                n => filled += n,
            }
        }
        if filled == 0 {
            return Ok(0);
        }
        self.tick = self.tick.wrapping_add(1);
        s.file = file;
        s.base = base;
        s.len = filled;
        s.eof = eof;
        s.used = self.tick;
        let n = filled.saturating_sub(rel).min(out.len());
        out[..n].copy_from_slice(&data[rel..rel + n]);
        Ok(n)
    }
}
static CACHE: Mutex<Cache> = Mutex::new(Cache::new());

/// Read one request in <=512 KiB arbitrated chunks. Small reads use the
/// 256 KiB aligned read-ahead cache; all disk I/O is kept outside caller locks.
pub(crate) fn read_at(
    file_id: u64,
    source_file: Option<&super::store::FileId>,
    class: u8,
    offset: u64,
    out: &mut [u8],
    mut raw: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
) -> std::io::Result<()> {
    if let Some(file) = source_file
        && read_prefetched_ssd_blocks(file, offset, out)
    {
        HDD_REQUEST_BYTES.fetch_add(out.len() as u64, Ordering::Relaxed);
        return Ok(());
    }
    update_stream_distance();
    let predictive = class > 0
        && stream_prefetch_enabled()
        && camera_speed_mps() >= 8.0
        && stream_headroom_green()
        && CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observe_sequential(file_id, offset, out.len());
    let mut done = 0usize;
    while done < out.len() {
        let len = (out.len() - done).min(PREEMPT);
        let at = offset + done as u64;
        throttle(class, len);
        let mut chunk_done = 0usize;
        {
            let _guard = acquire(class, file_id, at);
            while chunk_done < len {
                let ask = (len - chunk_done).min(MAX_REQUEST);
                let target = &mut out[done + chunk_done..done + chunk_done + ask];
                let n = CACHE.lock().unwrap_or_else(|e| e.into_inner()).read(
                    file_id,
                    at + chunk_done as u64,
                    target,
                    |buf, pos| raw(buf, pos),
                )?;
                if n == 0 {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                chunk_done += n;
            }
        }
        done += len;

        // After a confirmed forward sequence, fetch one next aligned block into
        // the bounded RAM cache. Yield the disk between normal chunks and skip
        // speculative I/O whenever urgent world traffic is waiting.
        if predictive {
            let end = at.saturating_add(chunk_done as u64);
            let next_base = end.saturating_add(BLOCK as u64 - 1) & !(BLOCK as u64 - 1);
            if next_base > at && !ARBITER.has_urgent_waiter() {
                throttle(class, BLOCK);
                if !ARBITER.has_urgent_waiter() {
                    let _guard = acquire(class, file_id, next_base);
                    if let Err(error) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).prefetch(
                        file_id,
                        next_base,
                        |buf, pos| read_raw_block(source_file, pos, buf, &mut raw),
                        |bytes| {
                            if let Some(file) = source_file {
                                super::store::keep_raw_block(file, next_base, bytes);
                            }
                        },
                    ) {
                        tracing::debug!(%error, "dstorage: predictive HDD read-ahead skipped");
                    }
                }
            }
        }
    }
    HDD_REQUEST_BYTES.fetch_add(out.len() as u64, Ordering::Relaxed);
    Ok(())
}

fn read_raw_block(
    file: Option<&super::store::FileId>,
    offset: u64,
    out: &mut [u8],
    mut raw: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
) -> std::io::Result<usize> {
    if let Some(file) = file
        && let Some(stored) = super::store::raw_block(file, offset, out.len())
    {
        let bytes = stored.bytes();
        out[..bytes.len()].copy_from_slice(bytes);
        return Ok(bytes.len());
    }
    raw(out, offset)
}

/// Serve complete requests from predicted blocks persisted on the SSD. The
/// lookup runs before HDD arbitration so flash latency cannot hold up urgent
/// world reads waiting for the spinning disk.
fn read_prefetched_ssd_blocks(file: &super::store::FileId, offset: u64, out: &mut [u8]) -> bool {
    if !raw_cache_enabled() || out.is_empty() {
        return false;
    }
    let Some(end) = offset
        .checked_add(out.len() as u64)
        .filter(|end| *end <= file.size)
    else {
        return false;
    };
    let mut cursor = offset;
    while cursor < end {
        let base = cursor & !(BLOCK as u64 - 1);
        let Some(stored) = super::store::raw_block(file, base, BLOCK) else {
            return false;
        };
        let bytes = stored.bytes();
        let within = (cursor - base) as usize;
        if within >= bytes.len() {
            return false;
        }
        let count = (bytes.len() - within).min((end - cursor) as usize);
        if count == 0 {
            return false;
        }
        let destination = (cursor - offset) as usize;
        out[destination..destination + count].copy_from_slice(&bytes[within..within + count]);
        cursor += count as u64;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_velocity_expands_stream_distance_only_with_green_headroom() {
        assert_eq!(stream_distance_bias(7.9, 2, 30.0), 30.0);
        assert_eq!(stream_distance_bias(25.0, 1, 30.0), 30.0);
        assert_eq!(stream_distance_bias(8.0, 2, 30.0), 30.0);
        assert!((stream_distance_bias(38.0, 2, 30.0) - 55.0).abs() < 0.001);
        assert_eq!(stream_distance_bias(38.0, 0, 30.0), 30.0);
    }

    #[test]
    fn request_classes_keep_animation_normal_and_prioritize_world_data() {
        assert_eq!(classify_path(r"G:\\game\\audio.rpf"), 0);
        assert_eq!(classify_path(r"G:\\game\\movies.rpf"), 0);
        assert_eq!(classify_path(r"G:\\game\\anim.rpf"), 1);
        assert_eq!(classify_path(r"G:\\game\\ttdb_maps.ttpf"), 1);
        assert_eq!(classify_path(r"G:\\game\\collision.rpf"), 2);
        assert_eq!(classify_path(r"G:\\game\\roads.ybn"), 2);
        assert_eq!(classify_path(r"G:\\game\\buildings\\downtown.ymap"), 2);
        assert_eq!(classify_path(r"G:\\game\\buildings\\downtown.ydr"), 2);
        assert_eq!(classify_path(r"G:\\game\\x64\\models\\city.ytd"), 1);
    }

    #[test]
    fn sequential_tracker_requires_forward_same_file_reads() {
        let mut c = Cache::new();
        assert!(!c.observe_sequential(9, 0, 4096));
        assert!(!c.observe_sequential(9, 4096, 4096));
        assert!(c.observe_sequential(9, 8192, 4096));
        assert!(!c.observe_sequential(9, 64 * 1024, 4096));
        assert!(!c.observe_sequential(10, 12 * 1024, 4096));
    }

    #[test]
    fn read_ahead_serves_adjacent_reads_from_memory() {
        let mut c = Cache::new();
        let mut disk_reads = 0;
        let mut first = [0u8; 1024];
        c.read(7, 0, &mut first, |buf, at| {
            disk_reads += 1;
            for (i, b) in buf.iter_mut().enumerate() {
                *b = (at as usize + i) as u8;
            }
            Ok(buf.len())
        })
        .unwrap();
        let before = disk_reads;
        let mut next = [0u8; 1024];
        c.read(7, 1024, &mut next, |_, _| {
            disk_reads += 1;
            Ok(0)
        })
        .unwrap();
        assert_eq!(disk_reads, before);
        assert_eq!(next[0], 0);
        assert_eq!(next[255], 255);
    }

    #[test]
    fn predictive_prefetch_populates_the_next_aligned_block() {
        let mut c = Cache::new();
        let mut disk_reads = 0;
        let prefetched = c
            .prefetch(
                11,
                BLOCK as u64,
                |buf, at| {
                    disk_reads += 1;
                    for (i, b) in buf.iter_mut().enumerate() {
                        *b = (at as usize + i) as u8;
                    }
                    Ok(buf.len())
                },
                |_| {},
            )
            .unwrap();
        assert_eq!(prefetched, BLOCK);
        let reads_after_prefetch = disk_reads;
        let mut next = [0u8; 128];
        let read = c
            .read(11, BLOCK as u64, &mut next, |_, _| {
                disk_reads += 1;
                Ok(0)
            })
            .unwrap();
        assert_eq!(read, next.len());
        assert_eq!(disk_reads, reads_after_prefetch);
        assert_eq!(next[0], 0);
        assert_eq!(next[1], 1);
    }

    #[test]
    fn large_reads_bypass_read_ahead() {
        let mut c = Cache::new();
        let mut out = vec![0; MAX_REQUEST + 1];
        let mut calls = 0;
        let n = c
            .read(9, 0, &mut out, |buf, _| {
                calls += 1;
                Ok(buf.len())
            })
            .unwrap();
        assert_eq!(n, out.len());
        assert_eq!(calls, 1);
    }

    #[test]
    fn c_look_prefers_forward_sweep_on_same_file() {
        let s = State {
            busy: true,
            granted: None,
            next: 1,
            active_file: 5,
            head: 100,
            waiters: vec![
                Waiter {
                    class: 1,
                    file: 5,
                    offset: 40,
                    id: 1,
                },
                Waiter {
                    class: 1,
                    file: 5,
                    offset: 120,
                    id: 2,
                },
            ],
        };
        let winner = (0..s.waiters.len())
            .min_by_key(|&i| s.key(&s.waiters[i]))
            .unwrap();
        assert_eq!(s.waiters[winner].id, 2);
    }
}

