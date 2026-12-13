//! HDD-aware DirectStorage requests in a conservative Hydra Soft mode.
//!
//! Raw HDD traffic is serialized and served in short, priority-aware extents.
//! The existing DirectStorage queue, decompression, staging and destination
//! handling stay intact. SSD and memory-source reads use the original path.

use std::cmp::Reverse;
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::FileExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const READ_CHUNK_BYTES: usize = 512 * 1024;
const READAHEAD_SLOTS: usize = 16;
const READAHEAD_BLOCK_BYTES: usize = 256 * 1024;
const READAHEAD_MAX_REQUEST: usize = 128 * 1024;
const READAHEAD_ALIGN_MASK: u64 = !4095u64;
const BACKGROUND_WINDOW: Duration = Duration::from_millis(50);
const BACKGROUND_MAX_BYTES: u64 = 8 << 20;
const BACKGROUND_MAX_CONCURRENT: usize = 2;

#[derive(Clone, Copy)]
enum Mode {
    Off,
    Auto,
    Force,
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        match std::env::var("LARP_DSTORAGE_PRIO_HDD")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("0" | "off" | "false" | "no") => Mode::Off,
            Some("1" | "force" | "on" | "true") => Mode::Force,
            _ => Mode::Auto,
        }
    })
}

/// Per-file facts used by the HDD scheduler. Auto mode never guesses when the
/// Windows seek-penalty query is unavailable: that file keeps the stock path.
pub(super) struct FileInfo {
    file_id: u64,
    class: u8,
    hdd: bool,
    read_ahead: bool,
}

static HDD_DETECTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkerPolicy {
    Any,
    UrgentOnly,
    FastOnly,
}

/// Keeps at least two DirectStorage workers off ordinary HDD misses when the
/// machine has enough workers. Those workers can continue serving SSD, memory
/// and decoded-cache hits while the HDD lane is doing its seek-ordered reads.
pub(super) fn worker_policy(index: usize, workers: usize) -> WorkerPolicy {
    if !HDD_DETECTED.load(std::sync::atomic::Ordering::Relaxed) {
        WorkerPolicy::Any
    } else if index == 0 || workers <= 1 {
        WorkerPolicy::Any
    } else if index == 1 && workers >= 3 {
        WorkerPolicy::UrgentOnly
    } else {
        WorkerPolicy::FastOnly
    }
}

impl FileInfo {
    pub(super) fn new(file: &std::fs::File, path: &str) -> Self {
        let selected = match mode() {
            Mode::Off => false,
            Mode::Force => true,
            Mode::Auto => file_is_hdd(file).unwrap_or(false),
        };
        if selected {
            HDD_DETECTED.store(true, std::sync::atomic::Ordering::Relaxed);
            static LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::info!(
                    path,
                    "dstorage: spinning HDD detected; priority scheduler and 512 KiB preemption enabled"
                );
            }
        }
        Self {
            file_id: file_id(path),
            class: request_class(path),
            hdd: selected,
            read_ahead: is_readahead_path(path),
        }
    }

    pub(super) fn is_hdd(&self) -> bool {
        self.hdd
    }

    pub(super) fn class(&self) -> u8 {
        self.class
    }
}

fn file_id(path: &str) -> u64 {
    path.to_ascii_lowercase()
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
        .max(1)
}

/// Hydra-style priority classes: collision/roads/core world are urgent (2),
/// all ordinary world assets and textures are normal (1), background media is
/// low (0). Cars, pedestrians, vegetation and buildings are not starved.
fn request_class(path: &str) -> u8 {
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit(['\\', '/']).next().unwrap_or("");
    if is_background_media(&lower, file) {
        return 0;
    }
    if is_core_world(file) || is_collision_or_roads(&lower, file) {
        return 2;
    }
    1
}

fn is_background_media(lower: &str, file: &str) -> bool {
    file.contains("audio")
        || file.contains("movies")
        || file.contains("movie")
        || file.contains("sfx")
        || file.contains("speech")
        || file.contains("radio")
        || file.contains("cutscene")
        || file.starts_with("anim")
        || lower.contains("\\audio\\")
        || lower.contains("/audio/")
        || lower.contains("\\movies\\")
        || lower.contains("/movies/")
        || lower.contains("\\cutscene\\")
        || lower.contains("/cutscene/")
}

fn is_core_world(file: &str) -> bool {
    file == "levels.rpf"
        || file.contains("navmesh")
        || file == "data.rpf"
        || file == "packs.rpf"
        || file.contains("script")
        || file == "common.rpf"
}

fn is_collision_or_roads(lower: &str, file: &str) -> bool {
    file.contains("collision")
        || file.contains("bounds")
        || file.contains("physics")
        || file.contains("navmesh")
        || file.contains("roads")
        || file.contains("_col_")
        || file.contains("_col.")
        || file.starts_with("col_")
        || file.ends_with(".ybn")
        || file.ends_with(".ybd")
        || file.ends_with(".ynv")
        || file.ends_with(".ynd")
        || lower.contains("\\collision\\")
        || lower.contains("/collision/")
        || lower.contains("\\bounds\\")
        || lower.contains("/bounds/")
        || lower.contains("\\roads\\")
        || lower.contains("/roads/")
}

fn is_readahead_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit(['\\', '/']).next().unwrap_or("");
    file.ends_with(".ttpf") || file == "levels.rpf"
}

/// Detects a physical spinning disk from the actual backing handle. This also
/// works when the title addresses its game files through a virtual G: drive,
/// because GetFinalPathNameByHandleW resolves the host path first.
pub(super) fn file_is_hdd(file: &std::fs::File) -> Option<bool> {
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    let mut buffer = vec![0u16; 512];
    // SAFETY: valid open file handle and writable UTF-16 output buffer.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            0,
        )
    } as usize;
    if length == 0 {
        return None;
    }
    if length >= buffer.len() {
        buffer.resize(length + 1, 0);
        // SAFETY: resized buffer fits the complete path and terminator.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                0,
            )
        } as usize;
        if length == 0 || length >= buffer.len() {
            return None;
        }
        buffer.truncate(length);
    } else {
        buffer.truncate(length);
    }
    drive_is_hdd(Path::new(&OsString::from_wide(&buffer)))
}

fn drive_is_hdd(path: &Path) -> Option<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    let value = path.to_string_lossy();
    let value = value.strip_prefix(r"\\?\").unwrap_or(&value);
    let bytes = value.as_bytes();
    if bytes.len() < 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    let drive = (bytes[0] as char).to_ascii_uppercase();
    let volume = format!(r"\\.\{drive}:");
    let wide: Vec<u16> = std::ffi::OsStr::new(&volume)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: NUL-terminated volume name; zero desired access needs no elevation.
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
    let mut output = [0u8; 12];
    let mut returned = 0u32;
    // SAFETY: valid volume handle and 12-byte query/output buffers.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            0x002D_1400,
            query.as_ptr().cast(),
            query.len() as u32,
            output.as_mut_ptr().cast(),
            output.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    // SAFETY: handle was opened above.
    unsafe { CloseHandle(handle) };
    if ok == 0 || returned < 9 {
        return None;
    }
    let size = u32::from_le_bytes(output[4..8].try_into().ok()?);
    (size >= 9).then_some(output[8] != 0)
}

#[derive(Clone, Copy)]
struct Waiter {
    class: u8,
    file_id: u64,
    offset: u64,
    id: u64,
}

struct ArbiterState {
    busy: bool,
    granted: Option<u64>,
    next_id: u64,
    last_file: u64,
    last_offset: u64,
    waiters: Vec<Waiter>,
}

impl ArbiterState {
    const fn new() -> Self {
        Self {
            busy: false,
            granted: None,
            next_id: 1,
            last_file: 0,
            last_offset: 0,
            waiters: Vec::new(),
        }
    }

    fn sort_key(&self, waiter: &Waiter) -> (Reverse<u8>, u8, u64, u64, u64) {
        let same_file = self.last_file != 0 && waiter.file_id == self.last_file;
        let (sweep, file) = if same_file && waiter.offset >= self.last_offset {
            (0u8, 0u64)
        } else if same_file {
            (1u8, 0u64)
        } else {
            (2u8, waiter.file_id)
        };
        (
            Reverse(waiter.class),
            sweep,
            file,
            waiter.offset,
            waiter.id,
        )
    }
}

struct Arbiter {
    state: Mutex<ArbiterState>,
    wake: Condvar,
}

struct ArbiterGuard {
    arbiter: &'static Arbiter,
}

impl Arbiter {
    const fn new() -> Self {
        Self {
            state: Mutex::new(ArbiterState::new()),
            wake: Condvar::new(),
        }
    }

    fn acquire(&'static self, class: u8, file_id: u64, offset: u64) -> ArbiterGuard {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.busy && state.granted.is_none() && state.waiters.is_empty() {
            state.busy = true;
            state.last_file = file_id;
            state.last_offset = offset;
            return ArbiterGuard { arbiter: self };
        }
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1).max(1);
        state.waiters.push(Waiter {
            class,
            file_id,
            offset,
            id,
        });
        while state.granted != Some(id) {
            state = self.wake.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.granted = None;
        state.last_file = file_id;
        state.last_offset = offset;
        ArbiterGuard { arbiter: self }
    }

    fn advance(&self, file_id: u64, end: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.last_file = file_id;
        state.last_offset = end;
    }

    fn release(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.waiters.is_empty() {
            state.busy = false;
            state.granted = None;
            return;
        }
        let winner = (0..state.waiters.len())
            .min_by_key(|&index| state.sort_key(&state.waiters[index]))
            .unwrap_or(0);
        let waiter = state.waiters.swap_remove(winner);
        state.busy = true;
        state.granted = Some(waiter.id);
        self.wake.notify_all();
    }
}

impl Drop for ArbiterGuard {
    fn drop(&mut self) {
        self.arbiter.release();
    }
}

static HDD_ARBITER: Arbiter = Arbiter::new();

struct BackgroundState {
    window_start: Instant,
    bytes: u64,
    running: usize,
}

struct BackgroundLimiter {
    state: Mutex<BackgroundState>,
    wake: Condvar,
}

struct BackgroundPermit {
    limiter: &'static BackgroundLimiter,
}

impl BackgroundLimiter {
    fn new() -> Self {
        Self {
            state: Mutex::new(BackgroundState {
                window_start: Instant::now(),
                bytes: 0,
                running: 0,
            }),
            wake: Condvar::new(),
        }
    }

    fn acquire(&'static self, bytes: usize) -> BackgroundPermit {
        let bytes = bytes as u64;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let now = Instant::now();
            if now.saturating_duration_since(state.window_start) >= BACKGROUND_WINDOW {
                state.window_start = now;
                state.bytes = 0;
            }
            if state.running < BACKGROUND_MAX_CONCURRENT
                && state.bytes.saturating_add(bytes) <= BACKGROUND_MAX_BYTES
            {
                state.running += 1;
                state.bytes += bytes;
                return BackgroundPermit { limiter: self };
            }
            let remaining = BACKGROUND_WINDOW
                .saturating_sub(now.saturating_duration_since(state.window_start));
            if remaining.is_zero() {
                continue;
            }
            let (next, _) = self
                .wake
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
    }
}

impl Drop for BackgroundPermit {
    fn drop(&mut self) {
        let mut state = self
            .limiter
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.running = state.running.saturating_sub(1);
        self.limiter.wake.notify_all();
    }
}

static BACKGROUND_LIMITER: OnceLock<BackgroundLimiter> = OnceLock::new();

struct ReadAheadSlot {
    file_id: u64,
    base: u64,
    valid: usize,
    eof: bool,
    used_at: u64,
    data: Option<Box<[u8]>>,
}

impl ReadAheadSlot {
    fn empty() -> Self {
        Self {
            file_id: 0,
            base: 0,
            valid: 0,
            eof: false,
            used_at: 0,
            data: None,
        }
    }
}

struct ReadAhead {
    slots: Vec<ReadAheadSlot>,
    tick: u64,
}

impl ReadAhead {
    fn new() -> Self {
        Self {
            slots: std::iter::repeat_with(ReadAheadSlot::empty)
                .take(READAHEAD_SLOTS)
                .collect(),
            tick: 0,
        }
    }

    fn cached(&mut self, file_id: u64, offset: u64, output: &mut [u8]) -> Option<usize> {
        let request_end = offset.checked_add(output.len() as u64)?;
        for slot in &mut self.slots {
            if slot.file_id != file_id
                || (slot.valid == 0 && !slot.eof)
                || offset < slot.base
            {
                continue;
            }
            let end = slot.base.saturating_add(slot.valid as u64);
            if request_end <= end {
                self.tick = self.tick.wrapping_add(1);
                slot.used_at = self.tick;
                let data = slot.data.as_deref()?;
                let start = (offset - slot.base) as usize;
                output.copy_from_slice(&data[start..start + output.len()]);
                return Some(output.len());
            }
            if slot.eof {
                self.tick = self.tick.wrapping_add(1);
                slot.used_at = self.tick;
                if offset >= end {
                    return Some(0);
                }
                let start = (offset - slot.base) as usize;
                let count = (slot.valid - start).min(output.len());
                let data = slot.data.as_deref()?;
                output[..count].copy_from_slice(&data[start..start + count]);
                return Some(count);
            }
        }
        None
    }

    fn read_through(
        &mut self,
        file_id: u64,
        offset: u64,
        output: &mut [u8],
        mut raw_read: impl FnMut(&mut [u8], u64) -> io::Result<usize>,
    ) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if output.len() > READAHEAD_MAX_REQUEST {
            return raw_read(output, offset);
        }
        if let Some(count) = self.cached(file_id, offset, output) {
            return Ok(count);
        }
        let base = offset & READAHEAD_ALIGN_MASK;
        let relative = (offset - base) as usize;
        let victim = self
            .slots
            .iter()
            .position(|slot| slot.file_id == file_id && slot.base == base)
            .or_else(|| self.slots.iter().position(|slot| slot.valid == 0 && !slot.eof))
            .unwrap_or_else(|| {
                self.slots
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, slot)| slot.used_at)
                    .map_or(0, |(index, _)| index)
            });
        let slot = &mut self.slots[victim];
        slot.file_id = 0;
        slot.valid = 0;
        slot.eof = false;
        let data = slot
            .data
            .get_or_insert_with(|| vec![0u8; READAHEAD_BLOCK_BYTES].into_boxed_slice());
        let mut filled = 0usize;
        let mut reached_eof = false;
        while filled < READAHEAD_BLOCK_BYTES {
            match raw_read(&mut data[filled..], base + filled as u64) {
                Ok(0) => {
                    reached_eof = true;
                    break;
                }
                Ok(count) => filled += count,
                Err(error) => return Err(error),
            }
        }
        if filled == 0 {
            return Ok(0);
        }
        self.tick = self.tick.wrapping_add(1);
        slot.file_id = file_id;
        slot.base = base;
        slot.valid = filled;
        slot.eof = reached_eof;
        slot.used_at = self.tick;
        let available = filled.saturating_sub(relative);
        let count = available.min(output.len());
        if count > 0 {
            output[..count].copy_from_slice(&data[relative..relative + count]);
        }
        Ok(count)
    }
}

static READ_AHEAD: OnceLock<Mutex<ReadAhead>> = OnceLock::new();

/// Reads at most one 512 KiB extent. The caller loops and retains the existing
/// Windows resource-retry behavior; the HDD arbiter is released between extents.
pub(super) fn read_step(
    file: &std::fs::File,
    info: &FileInfo,
    output: &mut [u8],
    offset: u64,
) -> io::Result<usize> {
    if output.is_empty() {
        return Ok(0);
    }
    let length = output.len().min(READ_CHUNK_BYTES);
    let slice = &mut output[..length];
    let _background = (info.class < 2).then(|| {
        BACKGROUND_LIMITER
            .get_or_init(BackgroundLimiter::new)
            .acquire(length)
    });
    let guard = HDD_ARBITER.acquire(info.class, info.file_id, offset);
    let mut actual_end = offset;
    let mut raw_read = |buffer: &mut [u8], at: u64| -> io::Result<usize> {
        let result = file.seek_read(buffer, at);
        if let Ok(count) = result {
            actual_end = at.saturating_add(count as u64);
        }
        result
    };
    let result = if info.read_ahead && slice.len() <= READAHEAD_MAX_REQUEST {
        READ_AHEAD
            .get_or_init(|| Mutex::new(ReadAhead::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .read_through(info.file_id, offset, slice, &mut raw_read)
    } else {
        raw_read(slice, offset)
    };
    if actual_end > offset {
        HDD_ARBITER.advance(info.file_id, actual_end);
    }
    drop(guard);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_priority_keeps_media_background_and_world_assets_normal() {
        assert_eq!(request_class(r"G:\audio.rpf"), 0);
        assert_eq!(request_class(r"G:\cutscenes\movie.rpf"), 0);
        assert_eq!(request_class(r"G:\levels.rpf"), 2);
        assert_eq!(request_class(r"G:\roads\roads.rpf"), 2);
        assert_eq!(request_class(r"G:\collision\sector.ybn"), 2);
        assert_eq!(request_class(r"G:\pack\buildings.rpf"), 1);
        assert_eq!(request_class(r"G:\data\vegetation.ttpf"), 1);
        assert_eq!(request_class(r"G:\data\vehicles\ttdb_vehicles.ttpf"), 1);
        assert_eq!(request_class(r"G:\data\peds\ttdb_peds.ttpf"), 1);
    }

    #[test]
    fn read_ahead_only_targets_streaming_texture_and_level_archives() {
        assert!(is_readahead_path(r"G:\data\ttdb\ttdb_props.ttpf"));
        assert!(is_readahead_path(r"G:\levels.rpf"));
        assert!(!is_readahead_path(r"G:\audio.rpf"));
        assert!(!is_readahead_path(r"G:\pack\core_restofworld.rpf"));
    }
}
