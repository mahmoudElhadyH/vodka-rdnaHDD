//! The console's DirectStorage (`XCRDAPI.dll`): a factory that opens files
//! and creates request queues and status arrays the title polls. Its
//! interfaces have grown since 2020 (new interface ids, new slots); the
//! slots here are the ones the title calls, read from its call
//! sites. Slots nobody has needed yet log their offset.
//!
//! Submitted requests of every queue run on one pool of workers, as the
//! console's hardware runs them: in parallel, started in queue order,
//! queues served by weighted round robin over their priorities (about 10x
//! per level, counted in bytes), with at most the staging buffer's worth of
//! compressed source in flight. Each request reads its source (a file or
//! memory), inflates zlib data and/or unpacks BCPack data, and writes the
//! destination, an address (a request whose destination is physical pages
//! fails, [`execute`]). Completion is what stays
//! in order: a status entry is written once every request enqueued before
//! it on its queue has finished, with the first failure (in queue order)
//! since the previous status entry, or success.
//!
//! A BCPack request from a file is served from the decoded-result store
//! when it holds the same request's bytes, and its decoded bytes are kept
//! there when not ([`store`]); every other request is decoded.
//! Diagnostics builds count the requests and their time ([`stats`]).
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use larp_formats::bcpack::{self, Tables};
use larp_gpu::mips::Destination;

mod stats;
mod store;

use stats::{Phase, Served, Stamp};

use super::xasync::{E_INVALIDARG, E_NOTIMPL, E_PENDING};
use super::xgameruntime::{Guid, HRESULT, Methods, Object, S_OK, add_ref, missing, put};
use crate::{HleModule, hle_export};

/// The factory interface the title asks for.
const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)`: the source ends early.
const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)`: a bad compressed stream.
const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;

type Out = *mut *mut c_void;

static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY => {
            put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast())
        }
        iid => {
            tracing::warn!(iid = ?iid.map(Guid::to_string), "DStorageGetFactory: unknown interface");
            E_NOINTERFACE
        }
    }
}

/// One of our objects with state: the runtime's object header (method
/// table first), a reference count, then `T`.
#[repr(C)]
struct Instance<T> {
    base: Object,
    refs: AtomicU32,
    state: T,
}

impl<T> Instance<T> {
    fn create(base: Object, state: T) -> *mut c_void {
        Box::into_raw(Box::new(Instance {
            base,
            refs: AtomicU32::new(1),
            state,
        }))
        .cast()
    }
}

extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    // SAFETY: an instance we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release<T>(this: *mut Instance<T>) -> u32 {
    // SAFETY: as above.
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference; created by `Instance::create`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn iid_text(iid: *const Guid) -> String {
    // SAFETY: the title passes a GUID (null tolerated).
    unsafe { iid.as_ref() }.map_or_else(|| "null".into(), Guid::to_string)
}

/// `HRESULT_FROM_WIN32` of a host error.
fn from_win32(error: &std::io::Error) -> HRESULT {
    error
        .raw_os_error()
        .map_or(E_INVALIDARG, |e| (0x8007_0000 | (e as u32 & 0xffff)) as i32)
}

// The factory.

type Factory = *const Object;

/// Opens `path` for reading; the file object owns the handle.
extern "system" fn open_file(_: Factory, path: *const u16, iid: *const Guid, out: Out) -> HRESULT {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    if path.is_null() {
        return E_INVALIDARG;
    }
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: the title passes a NUL-terminated path.
    let name = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(path, len))
    };
    if handle as isize == -1 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = name, %error, "dstorage: opening a file failed");
        return from_win32(&error);
    }
    tracing::debug!(path = name, iid = iid_text(iid), "dstorage: file opened");
    // SAFETY: a handle we just opened and nobody else owns.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    let id = store::FileId::of(&name, &file);
    let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), File::new(file, id, &name));
    put(out, file)
}

/// `(capacity, name, iid, out)`.
extern "system" fn create_status_array(
    _: Factory,
    capacity: u32,
    name: *const c_char,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    tracing::debug!(
        capacity,
        name = text(name),
        iid = iid_text(iid),
        "dstorage: status array"
    );
    let entries = (0..capacity).map(|_| AtomicI32::new(S_OK)).collect();
    let array = Instance::create(
        Object::new("dstorage status array", &STATUS_VTABLE),
        StatusArray { entries },
    );
    put(out, array)
}

/// The queue's description: as in 2020 (source type, capacity, priority,
/// name), plus a field the title sets to 1.
#[repr(C)]
struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    unknown: u64,
}

extern "system" fn create_queue(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let name = text(desc.name);
    tracing::debug!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name,
        unknown = desc.unknown,
        iid = iid_text(iid),
        "dstorage: queue"
    );
    let Some(scheduler) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let mut lanes = scheduler.lock();
    let id = lanes.next_id;
    lanes.next_id += 1;
    let lane = Lane::new(desc.priority, desc.capacity);
    lanes.lanes.insert(id, lane);
    drop(lanes);
    put(
        out,
        Instance::create(Object::new("dstorage queue", &QUEUE_VTABLE), Queue { id }),
    )
}

/// The title asks for 32 MiB and stops if this fails.
extern "system" fn set_staging_buffer_size(_: Factory, size: u32) -> HRESULT {
    tracing::debug!(size, "dstorage: staging buffer size");
    if let Some(scheduler) = scheduler() {
        scheduler.lock().staging = u64::from(size);
    }
    S_OK
}

fn text(name: *const c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated name from the title.
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

static FACTORY_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),            // 0x18 (2020: queue creation)
    open_file as *const (),               // 0x20
    create_status_array as *const (),     // 0x28
    missing::<6> as *const (),            // 0x30 (2020: CPU affinity)
    missing::<7> as *const (),            // 0x38 (2020: debug flags)
    set_staging_buffer_size as *const (), // 0x40
    missing::<9> as *const (),
    create_queue as *const (), // 0x50
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

// Files.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HddPrioMode {
    Off,
    Soft,
    Full,
}

impl HddPrioMode {
    fn parse(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("1" | "full") => Self::Full,
            Some("soft" | "2" | "on" | "true") => Self::Soft,
            _ => Self::Off,
        }
    }

    const fn is_on(self) -> bool {
        !matches!(self, Self::Off)
    }

    const fn readahead_for(self, soft_eligible: bool) -> bool {
        match self {
            Self::Full => true,
            Self::Soft => soft_eligible,
            Self::Off => false,
        }
    }
}

fn hdd_prio_mode() -> HddPrioMode {
    static MODE: OnceLock<HddPrioMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = HddPrioMode::parse(
            std::env::var("LARP_DSTORAGE_PRIO_HDD").ok().as_deref(),
        );
        match mode {
            HddPrioMode::Full => tracing::info!(
                "dstorage: Full HDD streaming enabled (global 256 KiB read-ahead, Direct I/O when supported, raw SSD cache)"
            ),
            HddPrioMode::Soft => tracing::info!(
                "dstorage: Soft HDD streaming enabled (.ttpf/levels.rpf read-ahead, below-normal workers)"
            ),
            HddPrioMode::Off => {}
        }
        mode
    })
}

fn hdd_priority_enabled() -> bool {
    hdd_prio_mode().is_on()
}

/// Soft-mode limits for non-urgent DirectStorage work, matching Hydra's
/// conservative HDD policy. Urgent world/collision requests are not throttled.
fn soft_bg_concurrency() -> usize {
    static CONCURRENCY: OnceLock<usize> = OnceLock::new();
    *CONCURRENCY.get_or_init(|| {
        std::env::var("LARP_DSTORAGE_SOFT_BG_CONC")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .map_or(2, |value| value.clamp(1, 8))
    })
}

fn soft_bg_bytes_per_window() -> u64 {
    static BYTES: OnceLock<u64> = OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("LARP_DSTORAGE_SOFT_MB_PER_FRAME")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map_or(8 << 20, |mb| mb.clamp(1, 128) << 20)
    })
}

const SOFT_BG_WINDOW: std::time::Duration = std::time::Duration::from_millis(50);

/// Whether the bounded HDD RAM read-ahead window is active.
fn hdd_read_ahead_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("LARP_DSTORAGE_READAHEAD")
            .ok()
            .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"))
            .unwrap_or(true)
    })
}

fn hdd_read_ahead_slots() -> usize {
    static SLOTS: OnceLock<usize> = OnceLock::new();
    *SLOTS.get_or_init(|| {
        std::env::var("LARP_DSTORAGE_READAHEAD_SLOTS")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .map_or(16, |value| value.clamp(1, 64))
    })
}

fn hdd_read_ahead_block_bytes() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("LARP_DSTORAGE_READAHEAD_KB")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .map_or(256, |value| value.clamp(64, 1024))
            .saturating_mul(1024)
    })
}

fn hdd_read_ahead_max_request() -> usize {
    (hdd_read_ahead_block_bytes() / 2).max(4096)
}

fn hdd_preempt_chunk_bytes() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("LARP_DSTORAGE_CHUNK_KB")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .map_or(512, |value| value.clamp(64, 4096))
            .saturating_mul(1024)
    })
}

fn world_priority_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("LARP_DSTORAGE_WORLD_PRIORITY")
            .ok()
            .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"))
            .unwrap_or_else(hdd_priority_enabled)
    })
}

/// Camera-velocity-aware streaming scheduling. Automatically follows the HDD mode
/// unless explicitly overridden with LARP_CAMERA_VELOCITY_PREFETCH=0|1.
pub fn camera_velocity_prefetch_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let enabled = match std::env::var("LARP_CAMERA_VELOCITY_PREFETCH") {
            Ok(value) if matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no") => false,
            Ok(value) if matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes") => true,
            _ => hdd_priority_enabled(),
        };
        if enabled {
            tracing::info!(
                "dstorage: camera-velocity-aware streaming scheduling enabled (world/collision priority; background-media throttling while moving)"
            );
        }
        enabled
    })
}

#[derive(Default)]
struct CameraVelocityTracker {
    previous_position: Option<[f32; 3]>,
    previous_at: Option<Instant>,
    velocity_ema: [f32; 3],
}

static CAMERA_SPEED_BITS: AtomicU32 = AtomicU32::new(0);
static CAMERA_LOOKAHEAD_BITS: AtomicU32 = AtomicU32::new(0);
static CAMERA_TARGET_BITS: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];

impl CameraVelocityTracker {
    const TELEPORT_DISTANCE_M: f32 = 150.0;
    const EMA_ALPHA: f32 = 0.35;
    const MIN_SPEED_MPS: f32 = 8.0;
    const LOOKAHEAD_SECONDS: f32 = 2.0;
    const MAX_LOOKAHEAD_M: f32 = 110.0;

    fn update(&mut self, position: [f32; 3], now: Instant) -> (f32, f32) {
        let Some(previous) = self.previous_position else {
            self.previous_position = Some(position);
            self.previous_at = Some(now);
            return (0.0, 0.0);
        };
        let Some(previous_at) = self.previous_at else {
            self.previous_position = Some(position);
            self.previous_at = Some(now);
            return (0.0, 0.0);
        };

        let dx = position[0] - previous[0];
        let dy = position[1] - previous[1];
        let dz = position[2] - previous[2];
        let distance = (dx * dx + dy * dy + dz * dz).sqrt();
        let dt = now.duration_since(previous_at).as_secs_f32();
        self.previous_position = Some(position);
        self.previous_at = Some(now);

        if !dt.is_finite() || dt <= 1.0e-4 || dt > 1.0 || distance > Self::TELEPORT_DISTANCE_M {
            self.velocity_ema = [0.0; 3];
            return (0.0, 0.0);
        }

        let alpha = Self::EMA_ALPHA;
        let retain = 1.0 - alpha;
        let raw = [dx / dt, dy / dt, dz / dt];
        for (ema, sample) in self.velocity_ema.iter_mut().zip(raw) {
            *ema = alpha * sample + retain * *ema;
        }
        let speed = (self.velocity_ema[0] * self.velocity_ema[0]
            + self.velocity_ema[1] * self.velocity_ema[1]
            + self.velocity_ema[2] * self.velocity_ema[2])
            .sqrt();
        let lookahead = if speed < Self::MIN_SPEED_MPS {
            0.0
        } else {
            ((speed - Self::MIN_SPEED_MPS) * Self::LOOKAHEAD_SECONDS)
                .clamp(0.0, Self::MAX_LOOKAHEAD_M)
        };
        (speed, lookahead)
    }
}

/// Called from the title's render-thread hook with the world-space camera position
/// and the viewport's forward axis. The predicted point is diagnostic and is
/// intentionally not used as a file offset: the title's world-to-archive index
/// is not exposed by this build.
pub fn update_camera_prediction(position: [f32; 3], forward: [f32; 3]) {
    if !camera_velocity_prefetch_enabled()
        || !position.iter().all(|v| v.is_finite())
        || !forward.iter().all(|v| v.is_finite())
    {
        return;
    }

    static TRACKER: OnceLock<Mutex<CameraVelocityTracker>> = OnceLock::new();
    let now = Instant::now();
    let Ok(mut tracker) = TRACKER.get_or_init(|| Mutex::new(CameraVelocityTracker::default())).try_lock() else {
        return;
    };
    let (speed, lookahead) = tracker.update(position, now);
    let length = (forward[0] * forward[0] + forward[1] * forward[1] + forward[2] * forward[2]).sqrt();
    let direction = if length.is_finite() && length > 1.0e-4 {
        [forward[0] / length, forward[1] / length, forward[2] / length]
    } else {
        [0.0; 3]
    };
    CAMERA_SPEED_BITS.store(speed.to_bits(), Ordering::Relaxed);
    CAMERA_LOOKAHEAD_BITS.store(lookahead.to_bits(), Ordering::Relaxed);
    for axis in 0..3 {
        CAMERA_TARGET_BITS[axis].store((position[axis] + direction[axis] * lookahead).to_bits(), Ordering::Relaxed);
    }
}

fn camera_speed_mps() -> f32 {
    f32::from_bits(CAMERA_SPEED_BITS.load(Ordering::Relaxed))
}

fn camera_lookahead_m() -> f32 {
    f32::from_bits(CAMERA_LOOKAHEAD_BITS.load(Ordering::Relaxed))
}

fn camera_predicted_position() -> [f32; 3] {
    std::array::from_fn(|axis| f32::from_bits(CAMERA_TARGET_BITS[axis].load(Ordering::Relaxed)))
}

/// File classes used to schedule submitted DirectStorage requests:
/// 0 = background media, 1 = normal assets, 2 = urgent world/collision data.
fn stream_class_for_path(path: &str) -> u8 {
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit(['\\', '/']).next().unwrap_or("");

    let background = file == "audio.rpf"
        || (file.starts_with("sfx") && file.ends_with(".rpf"))
        || file == "movies.rpf"
        || file.starts_with("cutscene")
        || file.starts_with("speech")
        || file.starts_with("radio");
    if background {
        return 0;
    }

    let core_world = matches!(
        file,
        "levels.rpf" | "navmeshes.rpf" | "data.rpf" | "packs.rpf" | "script.rpf" | "common.rpf"
    ) || file.ends_with("_script.rpf");
    let collision_or_roads = lower.contains("\\collision\\")
        || lower.contains("/collision/")
        || lower.contains("\\bounds\\")
        || lower.contains("/bounds/")
        || lower.contains("\\physics\\")
        || lower.contains("/physics/")
        || lower.contains("\\navmesh\\")
        || lower.contains("/navmesh/")
        || lower.contains("\\roads\\")
        || lower.contains("/roads/")
        || lower.contains("\\buildings\\")
        || lower.contains("/buildings/")
        || file.ends_with(".ymap")
        || file.ends_with(".ytyp")
        || file.ends_with(".ydr")
        || file.starts_with("col_")
        || file.contains("_col_")
        || file.contains("_col.")
        || file.ends_with(".ybn")
        || file.ends_with(".ybd")
        || file.ends_with(".ynv")
        || file.ends_with(".ynd");

    if core_world || collision_or_roads { 2 } else { 1 }
}

/// Effective class for a request. Background traffic is demoted while the camera
/// is moving quickly or the queue is backed up; unknown requests keep their queue class.
fn effective_request_class(
    lane_class: usize,
    stream_class: Option<u8>,
    world_priority: bool,
    camera_prefetch: bool,
    speed_mps: f32,
    lookahead_m: f32,
    pending: usize,
) -> usize {
    match stream_class {
        Some(2) if world_priority => 3,
        Some(2) => 1,
        Some(0) if !camera_prefetch => 0,
        Some(0) if speed_mps >= 10.0 || lookahead_m >= 4.0 || pending > 64 => 0,
        Some(0 | 1) => 1,
        _ => lane_class.min(3),
    }
}

/// Keep the camera-sensitive streaming classes covered by regression tests.
/// These are path-level scheduling hints, not world-coordinate asset predictions.
#[cfg(test)]
mod hdd_streaming_class_tests {
    use super::*;

    #[test]
    fn world_geometry_and_collision_are_urgent() {
        for path in [
            r"G:\game\levels.rpf",
            r"G:\game\roads\sector_12.ymap",
            r"G:\game\collision\bounds.ybn",
            r"G:\game\navmesh\district.ynv",
            r"G:\game\buildings\house.ydr",
        ] {
            assert_eq!(stream_class_for_path(path), 2, "{path}");
        }
    }

    #[test]
    fn background_media_never_steals_world_priority() {
        for path in [
            r"G:\game\audio.rpf",
            r"G:\game\sfx_city.rpf",
            r"G:\game\movies.rpf",
            r"G:\game\cutscene_intro.rpf",
        ] {
            assert_eq!(stream_class_for_path(path), 0, "{path}");
            assert!(!is_soft_readahead_path(path), "{path}");
        }
    }

    #[test]
    fn foliage_and_textures_are_eligible_for_readahead() {
        for path in [
            r"G:\game\vegetation\trees.ytyp",
            r"G:\game\textures\forest.ytd",
            r"G:\game\models\props.ydr",
        ] {
            assert!(is_soft_readahead_path(path), "{path}");
        }
    }

    #[test]
    fn priority_preserves_world_over_background_during_fast_motion() {
        assert_eq!(effective_request_class(0, Some(2), true, true, 30.0, 30.0, 100), 3);
        assert_eq!(effective_request_class(3, Some(0), true, true, 30.0, 30.0, 100), 0);
        assert_eq!(effective_request_class(1, Some(1), true, true, 30.0, 30.0, 100), 1);
    }

    #[test]
    fn teleport_discards_velocity_instead_of_prefetching_far_away() {
        let mut tracker = CameraVelocityTracker::default();
        let start = Instant::now();
        assert_eq!(tracker.update([0.0, 0.0, 0.0], start), (0.0, 0.0));
        let after = start + std::time::Duration::from_millis(100);
        assert_eq!(tracker.update([1000.0, 0.0, 0.0], after), (0.0, 0.0));
    }
}

fn is_soft_readahead_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit(['\\', '/']).next().unwrap_or("");
    let media = file == "audio.rpf"
        || file == "movies.rpf"
        || (file.starts_with("sfx") && file.ends_with(".rpf"))
        || file.starts_with("speech")
        || file.starts_with("radio")
        || file.starts_with("cutscene");
    if media {
        return false;
    }

    file.ends_with(".rpf")
        || file.ends_with(".ttpf")
        || [".ymap", ".ytyp", ".ydr", ".ytd", ".yft", ".ycd", ".ypt", ".ymt", ".yld", ".ybn", ".ybd", ".ynv", ".ynd"]
            .iter()
            .any(|extension| file.ends_with(extension))
        || ["\\collision\\", "/collision/", "\\bounds\\", "/bounds/", "\\physics\\", "/physics/",
            "\\navmesh\\", "/navmesh/", "\\roads\\", "/roads/", "\\buildings\\", "/buildings/",
            "\\models\\", "/models/", "\\textures\\", "/textures/", "\\vehicles\\", "/vehicles/",
            "\\props\\", "/props/", "\\vegetation\\", "/vegetation/"]
            .iter()
            .any(|part| lower.contains(part))
}

/// Direct I/O is opt-in: ordinary buffered handles remain the default on HDD,
/// matching Hydra's default and avoiding unnecessary NO_BUFFERING constraints.
fn direct_io_requested() -> bool {
    matches!(
        std::env::var("LARP_DSTORAGE_IO").ok().map(|value| value.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "on" | "true" | "yes" | "direct")
    )
}

fn raw_hdd_cache_requested() -> bool {
    match std::env::var("LARP_DSTORAGE_RAW_CACHE") {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "on" | "true" | "yes"
        ),
        Err(_) => hdd_prio_mode() == HddPrioMode::Full,
    }
}

struct File {
    file: std::fs::File,
    /// Reopened buffered handles, one per worker.
    readers: Mutex<Vec<std::fs::File>>,
    no_readers: AtomicBool,
    /// Reopened FILE_FLAG_NO_BUFFERING handles, one per worker.
    direct_readers: Mutex<Vec<std::fs::File>>,
    no_direct_readers: AtomicBool,
    /// Once the drive rejects Direct I/O, keep using the buffered path for this file.
    direct_io_disabled: AtomicBool,
    direct_io: bool,
    /// What the decoded-result store knows it by (`None`: its size and
    /// time could not be read; nothing of it is stored).
    id: Option<store::FileId>,
    /// Stable path identity used by the HDD arbiter and its small read-ahead cache.
    cache_id: u64,
    /// Enabled only when the launcher identifies the game volume as a rotational HDD.
    is_hdd: bool,
    /// Per-file streaming priority inferred once when DirectStorage opens the source.
    stream_class: u8,
    /// Hydra Soft mode limits read-ahead to these archive types.
    soft_readahead: bool,
}

impl File {
    fn new(file: std::fs::File, id: Option<store::FileId>, name: &str) -> Self {
        let cache_id = id.as_ref().map_or(0, store::FileId::cache_id);
        let is_hdd = hdd_priority_enabled();
        Self {
            file,
            readers: Mutex::new(Vec::new()),
            no_readers: AtomicBool::new(false),
            direct_readers: Mutex::new(Vec::new()),
            no_direct_readers: AtomicBool::new(false),
            direct_io_disabled: AtomicBool::new(false),
            direct_io: is_hdd && direct_io_requested(),
            id,
            cache_id,
            is_hdd,
            stream_class: stream_class_for_path(name),
            soft_readahead: is_soft_readahead_path(name),
        }
    }

    fn reopen_with_flags(&self, flags: u32) -> Option<std::fs::File> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, ReOpenFile};
        const GENERIC_READ: u32 = 0x8000_0000;
        // SAFETY: self.file is an open handle; ReOpenFile returns a new owned handle.
        let handle = unsafe { ReOpenFile(self.file.as_raw_handle(), GENERIC_READ, FILE_SHARE_READ, flags) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            // SAFETY: freshly opened handle owned exclusively by this File.
            Some(unsafe { std::fs::File::from_raw_handle(handle) })
        }
    }

    fn reader(&self) -> Option<std::fs::File> {
        if let Some(reader) = self.readers.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some(reader);
        }
        if self.no_readers.load(Ordering::Relaxed) {
            return None;
        }
        match self.reopen_with_flags(0) {
            Some(reader) => Some(reader),
            None => {
                if !self.no_readers.swap(true, Ordering::Relaxed) {
                    tracing::debug!(error = %std::io::Error::last_os_error(), "dstorage: ReOpenFile failed; using shared handle");
                }
                None
            }
        }
    }

    fn direct_reader(&self) -> Option<std::fs::File> {
        if !self.direct_io || self.direct_io_disabled.load(Ordering::Acquire) {
            return None;
        }
        if let Some(reader) = self.direct_readers.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some(reader);
        }
        if self.no_direct_readers.load(Ordering::Relaxed) {
            return None;
        }
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED};
        match self.reopen_with_flags(FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING) {
            Some(reader) => Some(reader),
            None => {
                self.no_direct_readers.store(true, Ordering::Release);
                if !self.direct_io_disabled.swap(true, Ordering::AcqRel) {
                    tracing::warn!(error = %std::io::Error::last_os_error(), "dstorage: Direct I/O handle unavailable; falling back to buffered reads");
                }
                None
            }
        }
    }
}

const HDD_READAHEAD_ALIGN_MASK: u64 = !4095u64;

#[inline]
fn hdd_chunk_len(remaining: usize, direct_io: bool) -> usize {
    let configured = hdd_preempt_chunk_bytes();
    // Leave one sector of headroom for an unaligned 4 KiB Direct I/O read.
    let direct_cap = DIRECT_IO_MAX_READ.saturating_sub(DIRECT_IO_SECTOR);
    let cap = if direct_io { configured.min(direct_cap) } else { configured };
    remaining.min(cap)
}

thread_local! {
    /// Priority class of the DirectStorage job currently running on this worker:
    /// 0 = low, 1 = normal, 2 = high/realtime.
    static CURRENT_JOB_CLASS: std::cell::Cell<u8> = const { std::cell::Cell::new(2) };
}

fn current_job_class() -> u8 {
    CURRENT_JOB_CLASS.with(std::cell::Cell::get)
}

struct JobClassGuard(u8);

impl JobClassGuard {
    fn enter(class: u8) -> Self {
        Self(CURRENT_JOB_CLASS.with(|current| current.replace(class)))
    }
}

impl Drop for JobClassGuard {
    fn drop(&mut self) {
        CURRENT_JOB_CLASS.with(|current| current.set(self.0));
    }
}

#[derive(Clone, Copy)]
struct HddWaiter {
    class: u8,
    file_id: u64,
    offset: u64,
    waiter_id: u64,
}

struct HddArbiterState {
    busy: bool,
    granted: Option<u64>,
    next_waiter_id: u64,
    last_file_id: u64,
    last_offset: u64,
    waiters: Vec<HddWaiter>,
}

impl HddArbiterState {
    fn new() -> Self {
        Self {
            busy: false,
            granted: None,
            next_waiter_id: 1,
            last_file_id: 0,
            last_offset: 0,
            waiters: Vec::new(),
        }
    }

    /// Highest request class wins; ties follow a C-LOOK sweep over the current file.
    fn waiter_sort_key(&self, waiter: &HddWaiter) -> (std::cmp::Reverse<u8>, u8, u64, u64, u64) {
        let same_file = self.last_file_id != 0 && waiter.file_id == self.last_file_id;
        let (sweep_tier, file_group) = if same_file && waiter.offset >= self.last_offset {
            (0u8, 0u64)
        } else if same_file {
            (1u8, 0u64)
        } else {
            (2u8, waiter.file_id)
        };
        (
            std::cmp::Reverse(waiter.class),
            sweep_tier,
            file_group,
            waiter.offset,
            waiter.waiter_id,
        )
    }
}

struct HddArbiter {
    state: Mutex<HddArbiterState>,
    cv: Condvar,
}

struct HddArbiterGuard {
    arbiter: &'static HddArbiter,
}

impl HddArbiter {
    fn new() -> Self {
        Self {
            state: Mutex::new(HddArbiterState::new()),
            cv: Condvar::new(),
        }
    }

    fn acquire(&'static self, class: u8, file_id: u64, offset: u64) -> HddArbiterGuard {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.busy && state.granted.is_none() && state.waiters.is_empty() {
            state.busy = true;
            if file_id != 0 {
                state.last_file_id = file_id;
            }
            state.last_offset = offset;
            return HddArbiterGuard { arbiter: self };
        }
        let waiter_id = state.next_waiter_id;
        state.next_waiter_id = state.next_waiter_id.wrapping_add(1).max(1);
        state.waiters.push(HddWaiter { class, file_id, offset, waiter_id });
        while state.granted != Some(waiter_id) {
            state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.granted = None;
        if file_id != 0 {
            state.last_file_id = file_id;
        }
        state.last_offset = offset;
        HddArbiterGuard { arbiter: self }
    }

    fn advance_head(&self, file_id: u64, new_offset: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if file_id != 0 {
            state.last_file_id = file_id;
        }
        state.last_offset = new_offset;
    }

    fn has_higher_waiter(&self, class: u8) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiters
            .iter()
            .any(|waiter| waiter.class > class)
    }

    fn release(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.waiters.is_empty() {
            state.busy = false;
            state.granted = None;
            return;
        }
        let best = (0..state.waiters.len())
            .min_by_key(|&index| state.waiter_sort_key(&state.waiters[index]))
            .unwrap_or(0);
        let winner = state.waiters.swap_remove(best);
        state.busy = true;
        state.granted = Some(winner.waiter_id);
        self.cv.notify_all();
    }
}

impl Drop for HddArbiterGuard {
    fn drop(&mut self) {
        self.arbiter.release();
    }
}

fn hdd_arbiter() -> &'static HddArbiter {
    static ARBITER: OnceLock<HddArbiter> = OnceLock::new();
    ARBITER.get_or_init(HddArbiter::new)
}

struct HddReadAheadSlot {
    cache_id: u64,
    base: u64,
    valid_len: usize,
    eof: bool,
    last_used: u64,
    data: Option<Box<[u8]>>,
}

impl HddReadAheadSlot {
    fn empty() -> Self {
        Self {
            cache_id: 0,
            base: 0,
            valid_len: 0,
            eof: false,
            last_used: 0,
            data: None,
        }
    }
}

struct HddSequenceSlot {
    cache_id: u64,
    last_end: u64,
    streak: u8,
    last_used: u64,
}

struct HddReadAhead {
    slots: Vec<HddReadAheadSlot>,
    sequences: Vec<HddSequenceSlot>,
    tick: u64,
}

impl HddReadAhead {
    fn new() -> Self {
        Self {
            slots: (0..hdd_read_ahead_slots()).map(|_| HddReadAheadSlot::empty()).collect(),
            sequences: Vec::with_capacity(32),
            tick: 0,
        }
    }

    /// Recognize a forward, same-file access pattern before issuing speculative I/O.
    fn observe_sequential(&mut self, cache_id: u64, offset: u64, len: usize) -> bool {
        if cache_id == 0 || len == 0 {
            return false;
        }
        let Some(end) = offset.checked_add(len as u64) else {
            return false;
        };
        self.tick = self.tick.wrapping_add(1);
        let Some(index) = self.sequences.iter().position(|slot| slot.cache_id == cache_id) else {
            let fresh = HddSequenceSlot { cache_id, last_end: end, streak: 0, last_used: self.tick };
            if self.sequences.len() < 32 {
                self.sequences.push(fresh);
            } else if let Some((index, _)) = self.sequences.iter().enumerate().min_by_key(|(_, slot)| slot.last_used) {
                self.sequences[index] = fresh;
            }
            return false;
        };
        let slot = &mut self.sequences[index];
        let adjacent_forward = offset >= slot.last_end && offset.saturating_sub(slot.last_end) <= 32 * 1024;
        slot.streak = if adjacent_forward { slot.streak.saturating_add(1) } else { 0 };
        slot.cache_id = cache_id;
        slot.last_end = end;
        slot.last_used = self.tick;
        slot.streak >= 2
    }

    /// Fills a bounded RAM slot with a speculative, aligned block from this same file.
    fn prefetch_block(
        &mut self,
        cache_id: u64,
        base: u64,
        mut raw_read: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
        keep_on_ssd: impl FnOnce(&[u8]),
    ) -> std::io::Result<usize> {
        if cache_id == 0 {
            return Ok(0);
        }
        let block_bytes = hdd_read_ahead_block_bytes();
        if self.slots.iter().any(|slot| slot.cache_id == cache_id && slot.base == base && slot.valid_len > 0) {
            return Ok(0);
        }
        if base.checked_add(block_bytes as u64).is_none() {
            return Ok(0);
        }
        self.tick = self.tick.wrapping_add(1);
        let victim = self.slots.iter().position(|slot| slot.valid_len == 0 && !slot.eof)
            .unwrap_or_else(|| self.slots.iter().enumerate().min_by_key(|(_, slot)| slot.last_used).map_or(0, |(index, _)| index));
        let slot = &mut self.slots[victim];
        slot.cache_id = 0;
        slot.valid_len = 0;
        slot.eof = false;
        let data = slot.data.get_or_insert_with(|| vec![0u8; block_bytes].into_boxed_slice());
        let mut filled = 0usize;
        let mut hit_eof = false;
        while filled < block_bytes {
            match raw_read(&mut data[filled..], base + filled as u64) {
                Ok(0) => { hit_eof = true; break; }
                Ok(count) => filled += count,
                Err(error) => return Err(error),
            }
        }
        if filled == 0 {
            return Ok(0);
        }
        keep_on_ssd(&data[..filled]);
        slot.cache_id = cache_id;
        slot.base = base;
        slot.valid_len = filled;
        slot.eof = hit_eof;
        slot.last_used = self.tick;
        Ok(filled)
    }

    fn try_read_cached(&mut self, cache_id: u64, offset: u64, out: &mut [u8]) -> Option<usize> {
        if out.is_empty() {
            return Some(0);
        }
        if cache_id == 0 || out.len() > hdd_read_ahead_max_request() {
            return None;
        }
        let req_end = offset.checked_add(out.len() as u64)?;
        for slot in &mut self.slots {
            if slot.cache_id != cache_id || (slot.valid_len == 0 && !slot.eof) || offset < slot.base {
                continue;
            }
            let slot_end = slot.base.saturating_add(slot.valid_len as u64);
            if req_end <= slot_end {
                self.tick = self.tick.wrapping_add(1);
                slot.last_used = self.tick;
                let relative = (offset - slot.base) as usize;
                let data = slot.data.as_deref().expect("valid read-ahead slot has data");
                out.copy_from_slice(&data[relative..relative + out.len()]);
                return Some(out.len());
            }
            if slot.eof {
                self.tick = self.tick.wrapping_add(1);
                slot.last_used = self.tick;
                if offset >= slot_end {
                    return Some(0);
                }
                let relative = (offset - slot.base) as usize;
                let count = (slot.valid_len - relative).min(out.len());
                let data = slot.data.as_deref().expect("valid read-ahead slot has data");
                out[..count].copy_from_slice(&data[relative..relative + count]);
                return Some(count);
            }
        }
        None
    }

    fn read_through(
        &mut self,
        cache_id: u64,
        offset: u64,
        out: &mut [u8],
        mut raw_read: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
    ) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if cache_id == 0 || out.len() > hdd_read_ahead_max_request() || offset.checked_add(out.len() as u64).is_none() {
            return raw_read(out, offset);
        }
        if let Some(count) = self.try_read_cached(cache_id, offset, out) {
            return Ok(count);
        }
        let base = offset & HDD_READAHEAD_ALIGN_MASK;
        let block_bytes = hdd_read_ahead_block_bytes();
        if base.checked_add(block_bytes as u64).is_none() {
            return raw_read(out, offset);
        }
        let relative = (offset - base) as usize;
        let victim = self
            .slots
            .iter()
            .position(|slot| slot.cache_id == cache_id && slot.base == base)
            .or_else(|| self.slots.iter().position(|slot| slot.valid_len == 0 && !slot.eof))
            .unwrap_or_else(|| {
                self.slots
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, slot)| slot.last_used)
                    .map_or(0, |(index, _)| index)
            });
        let slot = &mut self.slots[victim];
        slot.cache_id = 0;
        slot.valid_len = 0;
        slot.eof = false;
        let data = slot
            .data
            .get_or_insert_with(|| vec![0u8; block_bytes].into_boxed_slice());
        let mut filled = 0usize;
        let mut hit_eof = false;
        while filled < block_bytes {
            match raw_read(&mut data[filled..], base + filled as u64) {
                Ok(0) => {
                    hit_eof = true;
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
        slot.cache_id = cache_id;
        slot.base = base;
        slot.valid_len = filled;
        slot.eof = hit_eof;
        slot.last_used = self.tick;
        let available = filled.saturating_sub(relative);
        let count = available.min(out.len());
        if count > 0 {
            out[..count].copy_from_slice(&data[relative..relative + count]);
        }
        Ok(count)
    }
}

fn hdd_read_ahead() -> &'static Mutex<HddReadAhead> {
    static READ_AHEAD: OnceLock<Mutex<HddReadAhead>> = OnceLock::new();
    READ_AHEAD.get_or_init(|| Mutex::new(HddReadAhead::new()))
}

static FILE_VTABLE: Methods<8> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<File> as *const (),
    release::<File> as *const (),
    missing::<3> as *const (),
    missing::<4> as *const (),
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
]);

// Status arrays.

struct StatusArray {
    entries: Box<[AtomicI32]>,
}

type Array = *mut Instance<StatusArray>;

/// The result of the requests before entry `index`: pending, the first
/// failure, or success.
extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    // SAFETY: an array we created and the title still holds.
    let entries = &unsafe { &*this }.state.entries;
    entries
        .get(index as usize)
        .map_or(E_INVALIDARG, |e| e.load(Ordering::Acquire))
}

/// The title polls this (entry 0, a `Sleep(1)` loop) and never
/// reads the result itself.
extern "system" fn is_complete(this: Array, index: u32) -> bool {
    status_result(this, index) != E_PENDING
}

static STATUS_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
]);

// Queues.

/// A queue object: its lane in the scheduler.
struct Queue {
    id: u64,
}

impl Drop for Queue {
    fn drop(&mut self) {
        close_lane(self.id);
    }
}

type QueueRef = *const Instance<Queue>;

/// Every queue's requests, run by a pool of workers.
struct Scheduler {
    lanes: Mutex<Lanes>,
    /// Requests to start, or staging space freed.
    work: Condvar,
    /// A request finished (for full queues and `close`).
    finished: Condvar,
}

/// Priority weights per class (low, normal, high and real-time), as the
/// console's: about 10x per level, counted against request sizes.
const COST: [u64; 4] = [1000, 100, 10, 1];
/// The console's default staging buffer.
const STAGING: u64 = 32 << 20;
/// Maximum smaller requests that may bypass a blocked minimum-virtual-time
/// winner before `Lanes::start` pauses bypasses so in-flight staging drains.
const MAX_HOL_BYPASS: usize = 4;
/// Maximum queued requests a Full-mode fast worker scans per lane.
const FAST_SCAN_WINDOW: usize = 64;

#[derive(Clone, Copy)]
struct BlockedWinner {
    lane: u64,
    seq: u64,
    bypasses: usize,
}

struct Lanes {
    lanes: HashMap<u64, Lane>,
    next_id: u64,
    /// Submission order over all queues.
    next_seq: u64,
    /// Bytes of staging held by running requests, and the limit.
    staged: u64,
    staging: u64,
    /// A start waited for staging space since the last finish.
    starved: bool,
    /// Blocked minimum-virtual-time winner and its bypass count for HoL fairness.
    blocked: Option<BlockedWinner>,
    /// Running non-urgent reads admitted by the Soft HDD policy.
    soft_bg_running: usize,
    /// Running background-media reads (effective class 0), capped at one.
    soft_c0_running: usize,
    /// Rolling 50 ms byte budgets for normal assets and background media.
    soft_bg_window_start: Instant,
    soft_bg_window_bytes: u64,
    soft_c0_window_bytes: u64,
    /// Weighted round robin: each class's virtual time (bytes × cost), and
    /// the time of the last start; within a class, the lane clock of the
    /// last start.
    clock: [u64; 4],
    now: u64,
    lane_now: [u64; 4],
}

/// A queue's requests in the scheduler.
struct Lane {
    class: usize,
    capacity: usize,
    /// Bytes started, for round robin among the lanes of a class.
    clock: u64,
    /// Enqueued, not yet submitted.
    unsubmitted: Vec<Command>,
    /// Submitted, by sequence number: reads not started (with when they
    /// were submitted, and their destination: [`Command::Read`]), status
    /// entries not written, reads running, and failures not yet reported.
    reads: VecDeque<(u64, QueuedRequest, Stamp, Option<Destination>)>,
    statuses: VecDeque<(u64, Status)>,
    /// Reads running, each with its destination range if it names an
    /// address ([`Request::address_destination`]).
    running: BTreeMap<u64, Option<(usize, usize)>>,
    failures: BTreeMap<u64, HRESULT>,
    closed: bool,
}

// SAFETY: requests point into title memory and our own objects, which stay
// valid until the title has seen them complete; status arrays count their
// references atomically.
unsafe impl Send for Lane {}

/// A read a worker runs.
struct Job {
    lane: u64,
    seq: u64,
    /// Effective scheduler class, mapped to 0=low, 1=normal, 2=high.
    class: u8,
    request: QueuedRequest,
    /// Its destination ([`Command::Read`]), taken when it has run.
    into: Option<Destination>,
    /// Whether this job occupies a Soft-mode non-urgent concurrency slot.
    soft_bg_accounted: bool,
    /// Whether this job occupies the single background-media slot.
    soft_c0_accounted: bool,
    staging: u64,
    queued: Stamp,
}

// SAFETY: as for `Lane`.
unsafe impl Send for Job {}

#[cfg(windows)]
fn total_ram_gib() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut mem = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `dwLength` is initialized to the struct size and Windows fills the buffer.
    (unsafe { GlobalMemoryStatusEx(&mut mem) } != 0).then_some(mem.ullTotalPhys >> 30)
}

#[cfg(not(windows))]
fn total_ram_gib() -> Option<u64> {
    None
}

/// Physical-RAM worker tiers matching `larp_gpu::pipeline::make::memory_cap`.
///
/// Unset `LARP_DSTORAGE_WORKERS` shares system RAM with concurrent host
/// D3D12 pipeline compilation (~400–600 MiB working set per compile worker,
/// capped by the same tiers) and DirectStorage staging (`STAGING` = 32 MiB
/// default, plus per-worker decode allocations and thread stacks). Bounding
/// default decompression workers to `memory_cap(ram_gib)` (4 at <=16 GiB,
/// 6 at <=24 GiB, 12 at <=32 GiB, 16 at <=64 GiB, 24 above, 8 if unknown;
/// `GlobalMemoryStatusEx` rounds `ullTotalPhys >> 30` down, so 16/24/32/64 GiB
/// hosts typically report 15/23/31/63 GiB) prevents thread/allocator pressure
/// on high-core-count, 16–32 GiB PCs while workers run at
/// `THREAD_PRIORITY_BELOW_NORMAL`. Explicit `LARP_DSTORAGE_WORKERS` /
/// `DARNER_DSTORAGE_WORKERS` stays uncapped by RAM (`clamp(1, 64)`).
fn memory_cap(ram_gib: Option<u64>) -> usize {
    match ram_gib {
        Some(gb) if gb <= 16 => 4,
        Some(gb) if gb <= 24 => 6,
        Some(gb) if gb <= 32 => 12,
        Some(gb) if gb <= 64 => 16,
        Some(_) => 24,
        None => 8,
    }
}

fn dstorage_workers_for(ram_gib: Option<u64>, parallelism: usize) -> usize {
    parallelism.max(1).min(memory_cap(ram_gib))
}

/// The scheduler, with its workers started on first use; `None` if not
/// even one worker could start.
fn scheduler() -> Option<&'static Scheduler> {
    static SCHEDULER: OnceLock<Option<Scheduler>> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let scheduler = SCHEDULER
        .get_or_init(|| {
            Some(Scheduler {
                lanes: Mutex::new(Lanes {
                    lanes: HashMap::new(),
                    next_id: 0,
                    next_seq: 0,
                    staged: 0,
                    staging: STAGING,
                    starved: false,
                    blocked: None,
                    soft_bg_running: 0,
                    soft_c0_running: 0,
                    soft_bg_window_start: Instant::now(),
                    soft_bg_window_bytes: 0,
                    soft_c0_window_bytes: 0,
                    clock: [0; 4],
                    now: 0,
                    lane_now: [0; 4],
                }),
                work: Condvar::new(),
                finished: Condvar::new(),
            })
        })
        .as_ref()?;
    STARTED.call_once(|| {
        let mode = hdd_prio_mode();
        let parallelism = std::thread::available_parallelism().map_or(4, |n| n.get());
        let ecores = crate::modules::placement::background_ecores_count();
        // Hydra Full asks for at least eight workers; retain VODKA's physical-RAM
        // cap so a 16 GiB machine still defaults to four rather than oversubscribing.
        let target_parallelism = if mode == HddPrioMode::Full {
            parallelism.max(8)
        } else {
            parallelism
        };
        let workers = std::env::var("LARP_DSTORAGE_WORKERS")
            .or_else(|_| std::env::var("DARNER_DSTORAGE_WORKERS"))
            .ok()
            .and_then(|n| n.trim().parse::<usize>().ok())
            .map_or_else(
                || {
                    let base = dstorage_workers_for(total_ram_gib(), target_parallelism);
                    if ecores >= 4 { base.min(ecores) } else { base }
                },
                |n| n.clamp(1, 64),
            );
        let started = (0..workers)
            .filter(|i| {
                // Full reserves the first two threads for HDD misses; additional
                // workers drain memory, SSD and indexed persistent-cache hits.
                let allow_hdd_miss = mode != HddPrioMode::Full || *i < 2;
                std::thread::Builder::new()
                    .name(format!("dstorage {i}"))
                    .spawn(move || work(scheduler, mode, allow_hdd_miss))
                    .is_ok()
            })
            .count();
        tracing::debug!(workers = started, mode = ?mode, "dstorage: workers");
        larp_gpu::on_every_report(report_stream);
        #[cfg(feature = "diagnostics")]
        larp_gpu::on_report(stats::report);
    });
    Some(scheduler)
}

impl Scheduler {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn report_stream() {
    let (waiting, running) = depth_now();
    stats::report_stream(
        waiting,
        running,
        camera_speed_mps(),
        camera_lookahead_m(),
        camera_predicted_position(),
    );
}

/// Keeps BCPack requests' decoded bytes in `dir` (a folder of the cache)
/// across runs ([`store`]).
pub fn use_cache(dir: std::path::PathBuf) {
    store::open(dir);
}

/// Requests waiting for a worker and running, over every queue.
fn depth_now() -> (usize, usize) {
    let Some(scheduler) = scheduler() else {
        return (0, 0);
    };
    let lanes = scheduler.lock();
    lanes
        .lanes
        .values()
        .fold((0, 0), |(w, r), l| (w + l.reads.len(), r + l.running.len()))
}

/// A worker: runs the next read of the most deserving queue.
fn work(scheduler: &'static Scheduler, mode: HddPrioMode, allow_hdd_miss: bool) {
    crate::modules::placement::bind_background_ecores(true);
    #[cfg(windows)]
    // Full runs at NORMAL to keep streaming responsive; Soft stays BELOW_NORMAL
    // to preserve more CPU headroom for the game on HDD-bound scenes.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            THREAD_PRIORITY_NORMAL,
        };
        let priority = if mode == HddPrioMode::Soft {
            THREAD_PRIORITY_BELOW_NORMAL
        } else {
            THREAD_PRIORITY_NORMAL
        };
        SetThreadPriority(GetCurrentThread(), priority);
    }
    let mut lanes = scheduler.lock();
    loop {
        let next = if mode == HddPrioMode::Full && !allow_hdd_miss {
            lanes.start_fast()
        } else {
            lanes.start()
        };
        let Some(mut job) = next else {
            let retry_after = if mode == HddPrioMode::Soft {
                lanes.soft_budget_wait()
            } else {
                None
            };
            lanes = match retry_after {
                Some(wait) => scheduler
                    .work
                    .wait_timeout(lanes, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0,
                None => scheduler.work.wait(lanes).unwrap_or_else(|e| e.into_inner()),
            };
            continue;
        };
        drop(lanes);
        stats::started(job.queued);
        let result = {
            let _class_guard = JobClassGuard::enter(job.class);
            execute(&job.request, job.into.as_ref())
        };
        // Release source staging budget before synchronous mip landing so another
        // queued read can enter staging without waiting on GPU upload scheduling.
        if matches!(job.into, Some(Destination::Buffer(_))) && job.staging > 0 {
            let mut lanes = scheduler.lock();
            lanes.release_staging(&mut job);
            if std::mem::take(&mut lanes.starved) {
                scheduler.work.notify_all();
            }
        }
        // A read into a mip handle's transient buffer: its bytes are in
        // (or failed), and the buffer it completes is detiled and its copy
        // queued here, before the status entry after it is written
        // (`Lanes::finish`): a view the title writes after the status never
        // names a level whose copy is not queued. Its hold on the buffer's
        // memory goes with it.
        if let Some(into) = job.into.take() {
            larp_gpu::mips::landed(into, result.is_ok());
        }
        stats::finished(&job.request, *result.as_ref().unwrap_or(&Served::Failed));
        // Release the file handle before taking the scheduler lock and before
        // `Lanes::finish` publishes status completion (larp #5461).
        job.request.release_file();
        lanes = scheduler.lock();
        lanes.finish(&job, result.map(drop));
        if std::mem::take(&mut lanes.starved) {
            scheduler.work.notify_all();
        }
        scheduler.finished.notify_all();
    }
}

impl Lanes {
    /// Starts the next read of the class with the least virtual time, from
    /// its lane that has started the fewest bytes, if the staging buffer
    /// has room for it (or nothing else holds any). If the winning lane's
    /// front request exceeds remaining staging, allows up to `MAX_HOL_BYPASS`
    /// smaller front requests from other lanes to bypass, then pauses bypasses
    /// until in-flight staging drains enough for the blocked winner (or
    /// `staged == 0` for oversized requests).
    fn start(&mut self) -> Option<Job> {
        let soft_mode = hdd_prio_mode() == HddPrioMode::Soft;
        if soft_mode
            && Instant::now().saturating_duration_since(self.soft_bg_window_start) >= SOFT_BG_WINDOW
        {
            self.soft_bg_window_start = Instant::now();
            self.soft_bg_window_bytes = 0;
            self.soft_c0_window_bytes = 0;
        }

        if let Some(blocked) = self.blocked {
            let still_front = self
                .lanes
                .get(&blocked.lane)
                .and_then(|lane| lane.reads.front())
                .is_some_and(|(seq, ..)| *seq == blocked.seq);
            if !still_front {
                self.blocked = None;
            }
        }

        let camera_prefetch_on = camera_velocity_prefetch_enabled();
        let world_priority_on = world_priority_enabled();
        let use_path_priority = camera_prefetch_on || world_priority_on;
        let camera_speed = if camera_prefetch_on { camera_speed_mps() } else { 0.0 };
        let camera_lookahead = if camera_prefetch_on { camera_lookahead_m() } else { 0.0 };
        let pending: usize = self
            .lanes
            .values()
            .map(|lane| lane.unsubmitted.len() + lane.reads.len() + lane.running.len())
            .sum();

        let clock = self.clock;
        let staged = self.staged;
        let staging = self.staging;
        let key = |lane: &Lane, seq: u64, request: &QueuedRequest| {
            let class = if use_path_priority {
                effective_request_class(
                    lane.class,
                    request.stream_class,
                    world_priority_on,
                    camera_prefetch_on,
                    camera_speed,
                    camera_lookahead,
                    pending,
                )
            } else {
                lane.class
            };
            ((clock[class], class, lane.clock, seq), class)
        };
        let fits = |bytes: u64| staged == 0 || staged.saturating_add(bytes) <= staging;
        let soft_allowed = |class: usize, size: u64| {
            if !soft_mode || class >= 2 {
                return true;
            }
            if self.soft_bg_running >= soft_bg_concurrency() || (class == 0 && self.soft_c0_running >= 1) {
                return false;
            }
            let used = if class == 0 { self.soft_c0_window_bytes } else { self.soft_bg_window_bytes };
            used == 0 || used.saturating_add(size) <= soft_bg_bytes_per_window()
        };

        let (_, winner_id, winner_seq, winner_staging, winner_class, winner_size) = self
            .lanes
            .iter()
            .filter_map(|(&id, lane)| {
                let (seq, request, _, _) = lane.reads.front()?;
                let (priority_key, class) = key(lane, *seq, request);
                let size = u64::from(request.destination_size.max(request.source_size)).max(1);
                Some((priority_key, id, *seq, staging_bytes(request), class, size))
            })
            .min_by_key(|candidate| candidate.0)?;

        let winner_soft_blocked = !soft_allowed(winner_class, winner_size);
        let (id, class) = if winner_soft_blocked {
            // Soft-mode admission happens before staging is consumed. Other lanes,
            // especially urgent world/collision reads, remain eligible to run.
            let Some((_, bypass_id, bypass_class)) = self
                .lanes
                .iter()
                .filter_map(|(&id, lane)| {
                    let (seq, request, _, _) = lane.reads.front()?;
                    let (priority_key, class) = key(lane, *seq, request);
                    let size = u64::from(request.destination_size.max(request.source_size)).max(1);
                    (fits(staging_bytes(request)) && soft_allowed(class, size))
                        .then_some((priority_key, id, class))
                })
                .min_by_key(|candidate| candidate.0)
            else {
                self.starved = true;
                return None;
            };
            (bypass_id, bypass_class)
        } else if fits(winner_staging) {
            if self.blocked.is_some_and(|blocked| blocked.seq == winner_seq) {
                self.blocked = None;
            }
            (winner_id, winner_class)
        } else {
            // Preserve accumulated bypasses if another blocked leader takes
            // over while staged bytes are nonzero so alternating leaders cannot starve.
            let bypasses = self.blocked.map_or(0, |blocked| blocked.bypasses);
            if self.blocked.is_none_or(|blocked| blocked.seq != winner_seq) {
                self.blocked = Some(BlockedWinner {
                    lane: winner_id,
                    seq: winner_seq,
                    bypasses,
                });
            }
            if bypasses >= MAX_HOL_BYPASS {
                self.starved = true;
                stats::refused();
                return None;
            }
            let Some((_, bypass_id, bypass_class)) = self
                .lanes
                .iter()
                .filter_map(|(&id, lane)| {
                    let (seq, request, _, _) = lane.reads.front()?;
                    let (priority_key, class) = key(lane, *seq, request);
                    let size = u64::from(request.destination_size.max(request.source_size)).max(1);
                    (fits(staging_bytes(request)) && soft_allowed(class, size))
                        .then_some((priority_key, id, class))
                })
                .min_by_key(|candidate| candidate.0)
            else {
                self.starved = true;
                stats::refused();
                return None;
            };
            if let Some(blocked) = &mut self.blocked {
                blocked.bypasses += 1;
            }
            (bypass_id, bypass_class)
        };

        let lane = self.lanes.get_mut(&id)?;
        let (seq, request, queued, into) = lane.reads.pop_front()?;
        let staging = staging_bytes(&request);
        lane.running.insert(seq, request.address_destination());
        self.staged += staging;
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        let soft_bg_accounted = soft_mode && class < 2;
        let soft_c0_accounted = soft_bg_accounted && class == 0;
        if soft_bg_accounted {
            self.soft_bg_running += 1;
            if soft_c0_accounted {
                self.soft_c0_running += 1;
                self.soft_c0_window_bytes = self.soft_c0_window_bytes.saturating_add(size);
            } else {
                self.soft_bg_window_bytes = self.soft_bg_window_bytes.saturating_add(size);
            }
        }
        self.now = self.clock[class];
        self.clock[class] += size * COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        Some(Job {
            lane: id,
            seq,
            class: class.min(2) as u8,
            request,
            into,
            soft_bg_accounted,
            soft_c0_accounted,
            staging,
            queued,
        })
    }

    /// Full-mode fast workers take memory/SSD requests and verified-index
    /// cache candidates, but leave uncached HDD reads to the two I/O workers.
    fn start_fast(&mut self) -> Option<Job> {
        let staged = self.staged;
        let staging_limit = self.staging;
        let camera_prefetch_on = camera_velocity_prefetch_enabled();
        let world_priority_on = world_priority_enabled();
        let use_path_priority = camera_prefetch_on || world_priority_on;
        let camera_speed = if camera_prefetch_on { camera_speed_mps() } else { 0.0 };
        let camera_lookahead = if camera_prefetch_on { camera_lookahead_m() } else { 0.0 };
        let pending: usize = self
            .lanes
            .values()
            .map(|lane| lane.unsubmitted.len() + lane.reads.len() + lane.running.len())
            .sum();
        let mut winner: Option<((u64, usize, u64, u64), u64, usize, usize)> = None;

        for (&id, lane) in &self.lanes {
            for (index, (seq, request, _, _)) in lane.reads.iter().take(FAST_SCAN_WINDOW).enumerate() {
                if !request_is_fast_no_hdd(request) {
                    continue;
                }
                let need = staging_bytes(request);
                if staged > 0 && staged.saturating_add(need) > staging_limit {
                    continue;
                }
                let class = if use_path_priority {
                    effective_request_class(
                        lane.class,
                        request.stream_class,
                        world_priority_on,
                        camera_prefetch_on,
                        camera_speed,
                        camera_lookahead,
                        pending,
                    )
                } else {
                    lane.class
                };
                let key = (self.clock[class], class, lane.clock, *seq);
                if winner.as_ref().is_none_or(|(best, _, _, _)| key < *best) {
                    winner = Some((key, id, index, class));
                }
                // Keep FIFO order within each queue once an eligible entry is found.
                break;
            }
        }

        let Some((_, id, index, class)) = winner else {
            if self.lanes.values().any(|lane| !lane.reads.is_empty()) {
                self.starved = true;
            }
            return None;
        };
        let lane = self.lanes.get_mut(&id)?;
        let (seq, request, queued, into) = lane.reads.remove(index)?;
        let staging = staging_bytes(&request);
        lane.running.insert(seq, request.address_destination());
        self.staged += staging;
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        self.now = self.clock[class];
        self.clock[class] += size * COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        Some(Job {
            lane: id,
            seq,
            class: class.min(2) as u8,
            request,
            into,
            soft_bg_accounted: false,
            soft_c0_accounted: false,
            staging,
            queued,
        })
    }

    /// If queued non-urgent work is blocked only by its 50 ms byte budget,
    /// wake workers when the window rolls over. Concurrency limits wake on finish.
    fn soft_budget_wait(&self) -> Option<std::time::Duration> {
        if hdd_prio_mode() != HddPrioMode::Soft
            || self.soft_bg_running >= soft_bg_concurrency()
        {
            return None;
        }
        let camera_prefetch_on = camera_velocity_prefetch_enabled();
        let world_priority_on = world_priority_enabled();
        let use_path_priority = camera_prefetch_on || world_priority_on;
        let camera_speed = if camera_prefetch_on { camera_speed_mps() } else { 0.0 };
        let camera_lookahead = if camera_prefetch_on { camera_lookahead_m() } else { 0.0 };
        let pending: usize = self
            .lanes
            .values()
            .map(|lane| lane.unsubmitted.len() + lane.reads.len() + lane.running.len())
            .sum();
        let cap = soft_bg_bytes_per_window();
        let blocked_by_window = self.lanes.values().any(|lane| {
            let Some((_, request, _, _)) = lane.reads.front() else { return false };
            let class = if use_path_priority {
                effective_request_class(
                    lane.class,
                    request.stream_class,
                    world_priority_on,
                    camera_prefetch_on,
                    camera_speed,
                    camera_lookahead,
                    pending,
                )
            } else {
                lane.class
            };
            if class >= 2 || (class == 0 && self.soft_c0_running >= 1) {
                return false;
            }
            let size = u64::from(request.destination_size.max(request.source_size)).max(1);
            let used = if class == 0 { self.soft_c0_window_bytes } else { self.soft_bg_window_bytes };
            used > 0 && used.saturating_add(size) > cap
        });
        if !blocked_by_window {
            return None;
        }
        Some(
            SOFT_BG_WINDOW
                .saturating_sub(Instant::now().saturating_duration_since(self.soft_bg_window_start))
                .max(std::time::Duration::from_millis(1)),
        )
    }

    fn release_staging(&mut self, job: &mut Job) {
        self.staged -= std::mem::take(&mut job.staging);
    }

    fn finish(&mut self, job: &Job, result: Result<(), HRESULT>) {
        self.staged -= job.staging;
        if job.soft_bg_accounted {
            self.soft_bg_running = self.soft_bg_running.saturating_sub(1);
        }
        if job.soft_c0_accounted {
            self.soft_c0_running = self.soft_c0_running.saturating_sub(1);
        }
        if let Some(lane) = self.lanes.get_mut(&job.lane) {
            lane.running.remove(&job.seq);
            if let Err(hr) = result {
                lane.failures.insert(job.seq, hr);
            }
            lane.flush();
        }
    }

    /// Moves a queue's enqueued commands to the workers (on the title's
    /// Submit, or because the queue fills).
    fn submit(&mut self, id: u64) {
        let Some(class) = self.lanes.get(&id).map(|l| l.class) else {
            return;
        };
        // A class that had nothing waiting starts from now, not from the
        // credit it left behind.
        if !self
            .lanes
            .values()
            .any(|l| l.class == class && !l.reads.is_empty())
        {
            self.clock[class] = self.clock[class].max(self.now);
        }
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        if lane.reads.is_empty() {
            lane.clock = lane.clock.max(self.lane_now[class]);
        }
        let now = Stamp::now();
        for command in std::mem::take(&mut lane.unsubmitted) {
            let seq = self.next_seq;
            self.next_seq += 1;
            match command {
                Command::Read(request, into) => lane.reads.push_back((seq, request, now, into)),
                Command::Status(mut status) => {
                    status.submitted = now;
                    lane.statuses.push_back((seq, status));
                }
            }
        }
        lane.flush();
        stats::depth(self.lanes.values().map(|l| l.reads.len()).sum());
    }
}

impl Lane {
    fn new(priority: i8, capacity: u16) -> Lane {
        Lane {
            // 4 priority classes: -1=Low(0), 0=Normal(1), 1=High(2), 2=Realtime(3) (larpcity #4014).
            class: priority.clamp(-1, 2).wrapping_add(1) as usize,
            capacity: usize::from(capacity),
            clock: 0,
            unsubmitted: Vec::new(),
            reads: VecDeque::new(),
            statuses: VecDeque::new(),
            running: BTreeMap::new(),
            failures: BTreeMap::new(),
            closed: false,
        }
    }

    /// Requests and status entries held, submitted or not.
    fn entries(&self) -> usize {
        self.unsubmitted.len() + self.reads.len() + self.statuses.len() + self.running.len()
    }

    /// Writes the status entries whose earlier reads have all finished.
    fn flush(&mut self) {
        while let Some(&(seq, _)) = self.statuses.front() {
            let waiting = self.reads.front().map(|r| r.0);
            if waiting.into_iter().chain(self.running.first_key_value().map(|r| *r.0)).any(|s| s < seq) {
                return;
            }
            let Some((_, status)) = self.statuses.pop_front() else {
                return;
            };
            let later = self.failures.split_off(&seq);
            let first = std::mem::replace(&mut self.failures, later)
                .into_values()
                .next();
            status
                .entry()
                .store(first.unwrap_or(S_OK), Ordering::Release);
            stats::status_written(status.submitted);
        }
    }
}

/// Staging bytes a request holds while it runs: what it buffers between
/// the file and the destination. Raw reads go straight to their
/// destination, memory sources need none (as on the console).
fn staging_bytes(request: &Request) -> u64 {
    let buffered = request.options & (ZLIB | BCPACK) != 0;
    if buffered && request.options & MEMORY_SOURCE == 0 {
        u64::from(request.source_size)
    } else {
        0
    }
}

/// Notifies `larp_gpu::mips` that an unrun read's transient mip buffer failed
/// so its buffer and open mip-change counter are released. Must be called
/// without holding the scheduler lock.
fn drop_unrun(command: Command) {
    if let Command::Read(_, Some(into)) = command {
        larp_gpu::mips::landed(into, false);
    }
}

/// Ends a queue: what was not started is dropped, and this waits for the
/// reads already running (they write title memory).
fn close_lane(id: u64) {
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut dropped = Vec::new();
    let mut dropped_requests = Vec::new();
    let mut lanes = scheduler.lock();
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    lane.closed = true;
    for command in lane.unsubmitted.drain(..) {
        if let Command::Read(r, into) = command {
            dropped_requests.push(r);
            if let Some(into) = into {
                dropped.push(into);
            }
        }
    }
    for (_, r, _, into) in lane.reads.drain(..) {
        dropped_requests.push(r);
        if let Some(into) = into {
            dropped.push(into);
        }
    }
    lane.statuses.clear(); // releases their arrays
    while lanes.lanes.get(&id).is_some_and(|l| !l.running.is_empty()) {
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    lanes.lanes.remove(&id);
    scheduler.finished.notify_all();
    drop(lanes);
    drop(dropped_requests);
    for into in dropped {
        larp_gpu::mips::landed(into, false);
    }
}

/// A read request as the title builds it, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
    options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page
    /// numbers (such a request fails, [`execute`]).
    destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are where in the first page
    /// the destination starts.
    _page_offset: u64,
    destination_size: u32,
    /// Our file object, or with `MEMORY_SOURCE` an address.
    source: *const c_void,
    offset: u64,
    source_size: u32,
    /// Compressed size between two decompression stages; unused here.
    intermediate_size: u32,
    /// Matched by cancellation; the title leaves it 0.
    tag: u64,
    name: *const c_char,
}

impl Request {
    /// The range of title memory the read writes, if it names it by address
    /// (not with `PAGE_DESTINATION`).
    fn address_destination(&self) -> Option<(usize, usize)> {
        (self.options & PAGE_DESTINATION == 0).then_some((self.destination as usize, self.destination_size as usize))
    }

    /// Our file object for a file-backed request (`None` for memory sources,
    /// unsupported options that never dereference `source`, or null; larp #5461).
    fn file_source(&self) -> Option<*mut Instance<File>> {
        (self.options & !(ZLIB | BCPACK) == 0 && !self.source.is_null())
            .then(|| self.source.cast_mut().cast())
    }
}

/// A queued read request, holding a reference on its file source (if any) so
/// releasing an `IDStorageFile` after enqueueing cannot free it while the
/// request is still queued or running (larp #5461).
struct QueuedRequest {
    request: Request,
    /// Cached file class so scheduler selection does not chase raw file pointers.
    stream_class: Option<u8>,
}

impl QueuedRequest {
    fn new(request: Request) -> Self {
        let file = request.file_source();
        if let Some(file) = file {
            add_ref_instance(file);
        }
        let stream_class = if request.options & MEMORY_SOURCE != 0 {
            Some(if request.source_size <= 64 * 1024 { 2 } else { 1 })
        } else {
            file.map(|file| unsafe { &*file }.state.stream_class)
        };
        stats::submitted(stream_class);
        Self { request, stream_class }
    }

    /// Releases the held file reference early (outside the scheduler lock and
    /// before status completion is published).
    fn release_file(&mut self) {
        if let Some(file) = self.request.file_source() {
            self.request.source = std::ptr::null();
            release(file);
        }
    }
}

impl Drop for QueuedRequest {
    fn drop(&mut self) {
        self.release_file();
    }
}

impl std::ops::Deref for QueuedRequest {
    type Target = Request;

    fn deref(&self) -> &Request {
        &self.request
    }
}

/// Whether a read the layer serves, enqueued and not finished or dropped,
/// writes title memory in `[at, at + len)` by address: the streaming
/// allocator's question before it hands a released block out again
/// (`larp_gpu::pager` `install`).
pub fn destination_in_flight(at: usize, len: usize) -> bool {
    let Some(scheduler) = scheduler() else {
        return false;
    };
    let end = at.saturating_add(len.max(1));
    let meets = |d: Option<(usize, usize)>| d.is_some_and(|(a, n)| a < end && at < a.saturating_add(n.max(1)));
    let lanes = scheduler.lock();
    lanes.lanes.values().any(|l| {
        l.unsubmitted.iter().any(|c| matches!(c, Command::Read(r, _) if meets(r.address_destination())))
            || l.reads.iter().any(|r| meets(r.1.address_destination()))
            || l.running.values().any(|&d| meets(d))
    })
}

// Request options.
/// Inflate zlib (RFC 1950) data.
const ZLIB: u64 = 1;
/// Bits 1-4: decode BCPack data of this BC format number (0: none).
const BCPACK: u64 = 0xf << 1;
/// The destination is physical pages: the title's streaming pager's pool
/// named its pages so, and it does not run (`larp_gpu::pager`), so every
/// read names its destination by address. A request with it fails, said
/// once ([`execute`]).
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
// Bits 5-20 select a further transform, bit 23 a source in physical pages;
// The title's packages need neither, so requests with them fail.

enum Command {
    /// A read, with where its address destination lies, asked at its
    /// enqueue (`larp_gpu::mips::destination`; none for page
    /// destinations): from then on the request names that memory, and one
    /// in a mip handle's transient buffer holds the buffer's memory until
    /// the request has run (`larp_gpu::mips::landed`) or is dropped
    /// unrun (a queue closed).
    Read(QueuedRequest, Option<Destination>),
    Status(Status),
}


/// A status entry to write, holding a reference on its array.
struct Status {
    array: Array,
    index: u32,
    /// When the title submitted it.
    submitted: Stamp,
}

impl Drop for Status {
    fn drop(&mut self) {
        release(self.array);
    }
}

impl Status {
    fn entry(&self) -> &AtomicI32 {
        // SAFETY: we hold a reference; the index was checked when enqueued.
        &unsafe { &*self.array }.state.entries[self.index as usize]
    }
}

extern "system" fn enqueue_request(this: QueueRef, request: *const Request) {
    // SAFETY: the title passes its request (null tolerated).
    let Some(&request) = (unsafe { request.as_ref() }) else {
        return;
    };
    let into = request
        .address_destination()
        .map(|(at, len)| larp_gpu::mips::destination(at, len));
    queue(this, Command::Read(QueuedRequest::new(request), into));
}

extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    // SAFETY: the title passes an array we created (null tolerated).
    let Some(entries) = (unsafe { array.as_ref() }).map(|a| &a.state.entries) else {
        return;
    };
    let Some(entry) = entries.get(index as usize) else {
        tracing::warn!(index, "dstorage: status entry out of range");
        return;
    };
    entry.store(E_PENDING, Ordering::Release);
    add_ref_instance(array);
    queue(
        this,
        Command::Status(Status {
            array,
            index,
            submitted: Stamp::now(),
        }),
    );
}

/// Adds a command to the queue; blocks while the queue is full. A queue's
/// requests start at the title's Submit and not before.
///
/// The title fills a batch of up to 4,095 requests into a queue of 4,159
/// (`g_xmem_stream_batch_request_limit` 4095, set by sub_1428CB7D0; the
/// queue line in the log says its capacity) and only at its own Submit
/// (`xmem_pager_submit_vfn` 0x1400E88F0) makes their destinations: first
/// `xmem_pager_flush` 0x140F2C470 maps the batch's pages in its CPU window
/// (`XMemMapPhysicalPagesScatter`) and its GPU window (the page-mapping
/// copies) and writes each mapped page's physical frame into
/// `g_xmem_pager_page_frames` (`xmem_pager_set_page_frame` 0x1455AA6A0,
/// called only there), the array a page-destination request names; then
/// it enqueues the status entry and submits. A request started before
/// that reads the page array of the last mapping of those pages (no code
/// clears an entry when a page is unmapped: `xmem_pager_take_page_frame`
/// 0x14221BA60 leaves it) or zeros (`filled`), and an address destination
/// in the CPU window is written before its pages are mapped there: the
/// bytes go to the pages of the range's previous owner, and the pages the
/// title's resource gets keep what they held. The title sees the request
/// complete all the same and places the resource.
///
/// A queue submits on its own only when it is full and the title could
/// otherwise wait for room forever (never with the title's batches, which
/// fit).
fn queue(this: QueueRef, command: Command) {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        drop_unrun(command);
        return;
    };
    let mut lanes = scheduler.lock();
    loop {
        let Some(lane) = lanes.lanes.get(&id).filter(|l| !l.closed) else {
            drop(lanes);
            drop_unrun(command);
            return; // closed: dropped (a status releases its array; mip reads land failed)
        };
        // One slot stays free, as the console's count of empty slots says.
        if lane.entries() + 1 < lane.capacity.max(2) {
            break;
        }
        // Full with commands the title has not submitted: nothing would
        // ever make room. They go now.
        if !lane.unsubmitted.is_empty() {
            lanes.submit(id);
            scheduler.work.notify_all();
            continue;
        }
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        drop(lanes);
        drop_unrun(command);
        return;
    };
    lane.unsubmitted.push(command);
}

extern "system" fn submit(this: QueueRef) {
    let _zone = larp_tracy::zone!("dstorage: the title submits");
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let pending = lanes.lanes.get(&id).map_or(0, |l| l.unsubmitted.len());
    tracing::trace!(commands = pending, "dstorage: submit");
    lanes.submit(id);
    scheduler.work.notify_all();
}

/// Ends the queue whatever its reference count: what was not started never
/// completes, and this returns once the reads already running have
/// finished. The title calls this, not `Release`.
extern "system" fn close(this: QueueRef) {
    // SAFETY: as above.
    close_lane(unsafe { &*this }.state.id);
}

/// Says why a request failed; its result.
fn fail(request: &Request, hr: HRESULT, why: &str) -> HRESULT {
    tracing::warn!(
        options = format_args!("{:#x}", request.options),
        offset = request.offset,
        source_size = request.source_size,
        destination_size = request.destination_size,
        intermediate_size = request.intermediate_size,
        tag = request.tag,
        name = text(request.name),
        hr = format_args!("{:#010x}", hr as u32),
        "dstorage: request failed: {why}"
    );
    hr
}

/// Reads, inflates and/or unpacks, and writes one request; how it was
/// served.
fn execute(request: &Request, into: Option<&Destination>) -> Result<Served, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: request", "{} B", request.destination_size);
    let options = request.options;
    let fail = |hr: HRESULT, why: &str| fail(request, hr, why);
    if options & PAGE_DESTINATION != 0 {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::error!(
                options = format_args!("{options:#x}"),
                destination_size = request.destination_size,
                name = text(request.name),
                "dstorage: requests that name their destination by physical pages are not supported: they fail \
                 with their destinations unwritten"
            );
        });
        return Err(E_NOTIMPL);
    }
    if options & !(ZLIB | BCPACK | MEMORY_SOURCE) != 0 {
        return Err(fail(E_NOTIMPL, "unsupported options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err(fail(E_INVALIDARG, "no source or destination"));
    }
    let bc = ((options & BCPACK) >> 1) as u8;
    let size = request.destination_size as usize;
    if options & (ZLIB | BCPACK) == 0 {
        if request.source_size > request.destination_size {
            return Err(fail(E_INVALIDARG, "source larger than destination"));
        }
        let size = request.source_size as usize;
        // Small raw cache entries are only eligible for file-backed HDD reads.
        let raw_wanted = if raw_hdd_cache_requested() && file_is_hdd(request) {
            store::wanted(request, file_id(request), true)
        } else {
            None
        };
        if let Some(wanted) = &raw_wanted {
            if let Some(stored) = stats::timed(Phase::Store, || wanted.get())
                && stored.bytes().len() == size
            {
                stats::ssd_cache_hit(stored.bytes().len());
                stats::timed(Phase::Write, || {
                    into_destination(request, into, size, |out| {
                        out.copy_from_slice(stored.bytes());
                        Ok(size)
                    })
                })
                .map_err(|hr| fail(hr, "copying raw SSD cache hit"))?;
                return Ok(Served::Stored);
            } else {
                stats::ssd_cache_miss();
            }
        }
        // A file read into a title address is bounced through normal host memory:
        // the copy faults into the title's guarded-memory machinery correctly.
        let bounce = options & MEMORY_SOURCE == 0;
        let mut kept = None;
            stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                if !bounce {
                    return read_into(request, out).map(|()| size);
                }
                let mut data = vec![0; size];
                read_into(request, &mut data)?;
                if let Some(wanted) = &raw_wanted {
                    kept = stats::timed(Phase::Store, || wanted.keep(&data));
                }
                out.copy_from_slice(&data);
                Ok(size)
            })
        })
        .map_err(|hr| fail(hr, "copying"))?;
        if let (Some(wanted), Some(kept)) = (raw_wanted, kept) {
            wanted.put(kept);
        }
        return Ok(Served::Plain);
    }
    let tables = if bc != 0 { Some(bcpack_tables()?) } else { None };
    // The store: a BCPack request from a file it holds is written from
    // there, through the same destination path as a decode.
    let wanted = store::wanted(request, file_id(request), false);
    let stored = wanted.as_ref().and_then(|w| stats::timed(Phase::Store, || w.get()));
    if let Some(stored) = &stored {
        stats::ssd_cache_hit(stored.bytes().len());
    } else if wanted.is_some() {
        stats::ssd_cache_miss();
    }
    if let (Some(wanted), Some(stored)) = (&wanted, stored) {
        let bytes = stored.bytes();
        if store::check() {
            let mut decoded = vec![0; size];
            let n = unpacked_source(request, bc)
                .and_then(|source| unpack(request, bc, tables, &source, &mut decoded))
                .ok();
            wanted.checked(request, bytes, n.map(|n| &decoded[..n]));
        }
        let n = bytes.len().min(size);
        stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                out[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            })
        })?;
        return Ok(Served::Stored);
    }
    let source = unpacked_source(request, bc)?;
    let mut kept = None;
    stats::timed(Phase::Write, || {
        into_destination(request, into, size, |out| {
            let n = unpack(request, bc, tables, &source, out)?;
            if let Some(wanted) = &wanted {
                kept = stats::timed(Phase::Store, || wanted.keep(&out[..n]));
            }
            Ok(n)
        })
    })?;
    if let (Some(wanted), Some(kept)) = (wanted, kept) {
        wanted.put(kept);
    }
    tracing::trace!(
        options = format_args!("{options:#x}"),
        offset = request.offset,
        size,
        "dstorage: request done"
    );
    Ok(Served::Decoded)
}

/// Whether this request is backed by a file the launcher identified as HDD.
fn file_is_hdd(request: &Request) -> bool {
    if request.options & MEMORY_SOURCE != 0 || request.source.is_null() {
        return false;
    }
    // SAFETY: a file object created by open_file; requests hold a reference until completion.
    unsafe { &*request.source.cast::<Instance<File>>() }.state.is_hdd
}

/// A fast-worker hint: true when running the request should not need an HDD
/// miss. Indexed cache entries are only hints; the real cache read validates
/// the record and can still fall through to the normal HDD path if it is bad.
fn request_is_fast_no_hdd(request: &Request) -> bool {
    if request.options & MEMORY_SOURCE != 0 || request.source.is_null() {
        return true;
    }
    let Some(file) = request.file_source() else {
        return true;
    };
    // SAFETY: queued requests hold a reference to the opened file object.
    let instance = unsafe { &*file };
    let file = &instance.state;
    if !file.is_hdd {
        return true;
    }
    store::wanted(request, file.id.as_ref(), true).is_some_and(|wanted| wanted.is_indexed())
}

/// The store's name for a request's file (none for a memory source).
fn file_id(request: &Request) -> Option<&store::FileId> {
    if request.options & MEMORY_SOURCE != 0 {
        return None;
    }
    // SAFETY: a file object we created; the title keeps it open until the
    // request completes.
    unsafe { &*request.source.cast::<Instance<File>>() }
        .state
        .id
        .as_ref()
}

/// A compressed request's source as the last stage takes it: read, and
/// with zlib before BCPack (the console's order) inflated.
fn unpacked_source(request: &Request, bc: u8) -> Result<Cow<'static, [u8]>, HRESULT> {
    let source = read_source(request).map_err(|hr| fail(request, hr, "reading the source"))?;
    if bc != 0 && request.options & ZLIB != 0 {
        let mut packed = vec![0; request.intermediate_size as usize];
        let n = inflate(&source, &mut packed).map_err(|hr| fail(request, hr, "zlib"))?;
        packed.truncate(n);
        return Ok(Cow::Owned(packed));
    }
    Ok(source)
}

/// The last stage into `out` (the destination's size): BCPack with
/// `tables`, else zlib. Returns the bytes it produced.
fn unpack(request: &Request, bc: u8, tables: Option<&Tables>, source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    match tables {
        Some(tables) => stats::timed(Phase::Unpack, || bcpack::decode(bc, source, out, tables))
            .map(|()| out.len())
            .map_err(|e| fail(request, INVALID_DATA, &e.to_string())),
        None => inflate(source, out).map_err(|hr| fail(request, hr, "zlib")),
    }
}

/// Inflates a zlib stream into `out`, returning the bytes written. A stream
/// that ends short of `out` passes: the title's chunks fill it exactly, and
/// nothing says that is required.
fn inflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: inflate");
    stats::timed(Phase::Inflate, || inflate_into(source, out))
}

/// Whether `libdeflate` is used for whole-buffer zlib decompression (default ON;
/// set `LARP_INFLATE=zlib` to fall back to `zlib-rs`).
fn use_libdeflate() -> bool {
    static USE: OnceLock<bool> = OnceLock::new();
    *USE.get_or_init(|| {
        let on = !matches!(
            std::env::var("LARP_INFLATE").as_deref().map(str::trim),
            Ok("zlib") | Ok("zlib-rs") | Ok("0")
        );
        if on {
            tracing::info!("dstorage: zlib streams inflated with libdeflate 1.27 (set LARP_INFLATE=zlib for zlib-rs)");
        }
        on
    })
}

fn inflate_into(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    if use_libdeflate() {
        return inflate_libdeflate(source, out);
    }
    inflate_zlib(source, out)
}

fn inflate_libdeflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    thread_local! {
        static DECOMP: std::cell::RefCell<Option<larp_deflate::Decompressor>> =
            std::cell::RefCell::new(larp_deflate::Decompressor::new());
    }
    DECOMP.with_borrow_mut(|slot| {
        let Some(d) = slot.as_mut() else {
            return inflate_zlib(source, out);
        };
        let out_len = out.len();
        let mut scratch = [0u8; 1];
        let dest = if out_len == 0 { &mut scratch[..] } else { out };
        match d.zlib(source, dest) {
            Ok(written) if written <= out_len => Ok(written),
            other => {
                tracing::debug!(?other, "dstorage: libdeflate zlib stream");
                Err(INVALID_DATA)
            }
        }
    })
}

fn inflate_zlib(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    thread_local! {
        static INFLATE: std::cell::RefCell<zlib_rs::Inflate> =
            std::cell::RefCell::new(zlib_rs::Inflate::new(true, 15));
    }
    INFLATE.with_borrow_mut(|state| {
        state.reset(true);
        // `Inflate::decompress` cannot distinguish a valid empty stream from
        // an insufficient buffer when `avail_out == 0`, so use a 1-byte scratch
        // destination and verify `written <= out_len` afterward.
        let out_len = out.len();
        let mut scratch = [0u8; 1];
        let dest = if out_len == 0 { &mut scratch[..] } else { out };
        let (mut in_pos, mut out_pos) = (0usize, 0usize);
        let status = loop {
            match state.decompress(
                &source[in_pos..],
                &mut dest[out_pos..],
                zlib_rs::InflateFlush::NoFlush,
            ) {
                Ok(zlib_rs::Status::StreamEnd) => break Ok(zlib_rs::Status::StreamEnd),
                Ok(zlib_rs::Status::Ok) => {
                    let next_in = state.total_in() as usize;
                    let next_out = state.total_out() as usize;
                    if next_in == in_pos && next_out == out_pos {
                        break Ok(zlib_rs::Status::BufError);
                    }
                    in_pos = next_in;
                    out_pos = next_out;
                }
                other => break other,
            }
        };
        let written = state.total_out() as usize;
        match status {
            Ok(zlib_rs::Status::StreamEnd) if written <= out_len => Ok(written),
            other => {
                tracing::debug!(?other, "dstorage: zlib stream");
                Err(INVALID_DATA)
            }
        }
    })
}

/// The BCPack format's constant tables, parsed once for the process. If
/// they do not parse every BCPack request fails: one warning, then debug.
fn bcpack_tables() -> Result<&'static Tables, HRESULT> {
    static TABLES: OnceLock<Result<Tables, String>> = OnceLock::new();
    static WARNED: AtomicBool = AtomicBool::new(false);
    match TABLES.get_or_init(load_bcpack_tables) {
        Ok(tables) => Ok(tables),
        Err(why) if !WARNED.swap(true, Ordering::Relaxed) => {
            tracing::warn!("dstorage: BCPack requests fail: {why}");
            Err(E_NOTIMPL)
        }
        Err(_) => {
            tracing::trace!("dstorage: BCPack request failed: no tables");
            Err(E_NOTIMPL)
        }
    }
}

/// The tables larp ships with.
fn load_bcpack_tables() -> Result<Tables, String> {
    Tables::builtin().map_err(|e| format!("the built-in BCPack tables: {e}"))
}

/// A compressed request's source: borrowed from memory, or read from the
/// file.
fn read_source(request: &Request) -> Result<Cow<'static, [u8]>, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read the source");
    let size = request.source_size as usize;
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `size` bytes until completion.
        let bytes = unsafe { std::slice::from_raw_parts(request.source.cast(), size) };
        return Ok(Cow::Borrowed(bytes));
    }
    let mut bytes = vec![0; size];
    read_into(request, &mut bytes)?;
    Ok(Cow::Owned(bytes))
}

/// Fills `out` (the source size) from the request's file or memory.
fn read_into(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read");
    stats::timed(Phase::Read, || read_from(request, out))
}

/// The waits between reads that Windows refused for want of a resource, in ms.
const RETRY_WAITS: [u64; 8] = [2, 5, 10, 20, 50, 100, 300, 1000];

/// ERROR_NO_SYSTEM_RESOURCES (1450), ERROR_NONPAGED_SYSTEM_RESOURCES (1451),
/// ERROR_PAGED_SYSTEM_RESOURCES (1452), ERROR_WORKING_SET_QUOTA (1453),
/// ERROR_COMMITMENT_LIMIT (1455), ERROR_NOT_ENOUGH_MEMORY (8),
/// ERROR_OUTOFMEMORY (14): a read that may succeed a moment later.
fn transient(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(8 | 14 | 1450 | 1451 | 1452 | 1453 | 1455))
}

fn retried(error: &std::io::Error) {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!(%error, "dstorage: Windows refused a read for want of a resource; it is read again after a wait (said once)");
    }
}

/// Whether a Direct I/O error means this volume/driver does not support
/// the unbuffered request shape. Disable it for this open file and retry buffered.
fn direct_io_unsupported(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::InvalidInput
        || matches!(error.raw_os_error(), Some(1 | 50 | 87 | 1784))
}

/// One positional read, retrying transient Windows resource failures and
/// falling back to the ordinary cached file handle if Direct I/O is rejected.
fn read_file_once(
    entry: &File,
    buffered: &std::fs::File,
    direct: Option<&std::fs::File>,
    out: &mut [u8],
    offset: u64,
) -> std::io::Result<usize> {
    let mut waited = 0;
    loop {
        let read_started = Instant::now();
        let result = if direct.is_some() && !entry.direct_io_disabled.load(Ordering::Acquire) {
            read_direct(direct.expect("checked Direct I/O handle"), out, offset)
        } else {
            buffered.seek_read(out, offset)
        };
        if let Ok(count) = &result && entry.is_hdd {
            stats::hdd_read(*count, read_started.elapsed());
        }
        match result {
            Err(error) if direct.is_some() && direct_io_unsupported(&error) => {
                if !entry.direct_io_disabled.swap(true, Ordering::AcqRel) {
                    tracing::warn!(%error, "dstorage: Direct I/O rejected by the drive; switching this file to buffered reads");
                }
                continue;
            }
            Err(error) if direct.is_some() && transient(&error) && waited < RETRY_WAITS.len() => {
                retried(&error);
                std::thread::sleep(std::time::Duration::from_millis(RETRY_WAITS[waited]));
                waited += 1;
            }
            Err(error) if direct.is_some() => {
                if !entry.direct_io_disabled.swap(true, Ordering::AcqRel) {
                    tracing::warn!(%error, "dstorage: Direct I/O read failed; switching this file to buffered reads");
                }
                continue;
            }
            Err(error) if transient(&error) && waited < RETRY_WAITS.len() => {
                retried(&error);
                std::thread::sleep(std::time::Duration::from_millis(RETRY_WAITS[waited]));
                waited += 1;
            }
            other => return other,
        }
    }
}

/// Waits for one Windows overlapped read to complete before returning its buffer.
fn read_overlapped(file: &std::fs::File, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_HANDLE_EOF, ERROR_IO_PENDING, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent};

    struct Event(HANDLE);
    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: this thread-local event is owned by this wrapper.
            unsafe { CloseHandle(self.0) };
        }
    }
    thread_local! {
        static DONE: Event = Event(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) });
    }
    DONE.with(|done| {
        if done.0.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // Reset the manual-reset event before reusing the OVERLAPPED structure.
        if unsafe { ResetEvent(done.0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut overlapped = OVERLAPPED { hEvent: done.0, ..Default::default() };
        overlapped.Anonymous.Anonymous.Offset = offset as u32;
        overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        let len = out.len().min(1 << 30) as u32;
        let mut completed = 0u32;
        // SAFETY: out and OVERLAPPED remain valid until GetOverlappedResult completes.
        let started = unsafe {
            ReadFile(
                file.as_raw_handle(),
                out.as_mut_ptr(),
                len,
                std::ptr::null_mut(),
                &mut overlapped,
            )
        } != 0;
        let mut error = std::io::Error::last_os_error();
        let success = if started || error.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
            // SAFETY: the operation and buffer remain alive until this wait returns.
            let ok = unsafe { GetOverlappedResult(file.as_raw_handle(), &overlapped, &mut completed, 1) } != 0;
            error = std::io::Error::last_os_error();
            ok
        } else {
            false
        };
        if success {
            Ok(completed as usize)
        } else if error.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) {
            Ok(0)
        } else {
            Err(error)
        }
    })
}

const DIRECT_IO_SECTOR: usize = 4096;
const DIRECT_IO_MAX_READ: usize = 1 << 20;

/// Returns the sector-aligned (offset, length, prefix) covering a requested range.
fn direct_io_layout(offset: u64, len: usize) -> Option<(u64, usize, usize)> {
    let sector = DIRECT_IO_SECTOR as u64;
    let prefix = usize::try_from(offset % sector).ok()?;
    let aligned_len = prefix.checked_add(len)?.checked_add(DIRECT_IO_SECTOR - 1)?
        & !(DIRECT_IO_SECTOR - 1);
    if aligned_len == 0 || aligned_len > DIRECT_IO_MAX_READ {
        return None;
    }
    Some((offset - prefix as u64, aligned_len, prefix))
}

/// Reads unbuffered from the aligned sectors surrounding the requested bytes.
/// The caller uses a per-worker handle opened with OVERLAPPED | NO_BUFFERING.
fn read_direct(file: &std::fs::File, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    let Some((aligned_offset, aligned_len, prefix)) = direct_io_layout(offset, out.len()) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    if offset.is_multiple_of(DIRECT_IO_SECTOR as u64)
        && out.len().is_multiple_of(DIRECT_IO_SECTOR)
        && (out.as_ptr() as usize).is_multiple_of(DIRECT_IO_SECTOR)
    {
        return read_overlapped(file, out, offset);
    }
    thread_local! {
        static BUFFER: std::cell::RefCell<Vec<u8>> =
            std::cell::RefCell::new(vec![0u8; DIRECT_IO_MAX_READ + DIRECT_IO_SECTOR]);
    }
    BUFFER.with_borrow_mut(|buffer| {
        let skip = buffer.as_ptr().align_offset(DIRECT_IO_SECTOR);
        let aligned = &mut buffer[skip..skip + aligned_len];
        let read = read_overlapped(file, aligned, aligned_offset)?;
        let count = read.saturating_sub(prefix).min(out.len());
        if count > 0 {
            out[..count].copy_from_slice(&aligned[prefix..prefix + count]);
        }
        Ok(count)
    })
}

/// Serve a file-backed source range from a previously predicted aligned SSD block.
/// This is the compressed or raw source data, not the decoded destination; the
/// key includes archive identity, block offset and length, so smaller subranges hit too.
fn read_prefetched_raw_blocks(file: &store::FileId, offset: u64, out: &mut [u8]) -> bool {
    let block_bytes = hdd_read_ahead_block_bytes();
    if block_bytes == 0 || block_bytes > (256 << 10) || out.is_empty() {
        return false;
    }
    let end = match offset.checked_add(out.len() as u64) {
        Some(end) if end <= file.size() => end,
        _ => return false,
    };
    let mut cursor = offset;
    while cursor < end {
        let base = cursor / block_bytes as u64 * block_bytes as u64;
        let expected = file.size().saturating_sub(base).min(block_bytes as u64) as u32;
        let Some(stored) = store::raw_block(file, base, expected) else {
            return false;
        };
        let bytes = stored.bytes();
        if bytes.len() != expected as usize {
            return false;
        }
        let within = (cursor - base) as usize;
        let count = (bytes.len() - within).min((end - cursor) as usize);
        if count == 0 {
            return false;
        }
        let destination = (cursor - offset) as usize;
        out[destination..destination + count].copy_from_slice(&bytes[within..within + count]);
        stats::ssd_cache_hit(count);
        cursor += count as u64;
    }
    true
}

fn read_from(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `out.len()` bytes until completion.
        out.copy_from_slice(unsafe { std::slice::from_raw_parts(request.source.cast(), out.len()) });
        return Ok(());
    }
    // SAFETY: a file object we created; the title keeps it open.
    let entry = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    let use_readahead = entry.is_hdd
        && hdd_prio_mode().readahead_for(entry.soft_readahead)
        && hdd_read_ahead_enabled()
        && entry.cache_id != 0;
    if use_readahead && out.len() <= hdd_read_ahead_max_request() {
        let cached = hdd_read_ahead()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_read_cached(entry.cache_id, request.offset, out);
        if let Some(count) = cached {
            stats::ram_readahead_hit(count);
            if count == 0 {
                return Err(END_OF_FILE);
            }
            if count == out.len() {
                return Ok(());
            }
        }
    }
    if entry.is_hdd
        && raw_hdd_cache_requested()
        && let Some(file_id) = entry.id.as_ref()
        && read_prefetched_raw_blocks(file_id, request.offset, out)
    {
        return Ok(());
    }
    let direct_owned = if out.is_empty() { None } else { entry.direct_reader() };
    let owned = if direct_owned.is_none() { entry.reader() } else { None };
    let file = owned.as_ref().unwrap_or(&entry.file);
    let direct_file = direct_owned.as_ref();
    let predictive_sequence = use_readahead
        && entry.stream_class > 0
        && camera_lookahead_m() >= 8.0
        && hdd_read_ahead().lock().unwrap_or_else(|e| e.into_inner())
            .observe_sequential(entry.cache_id, request.offset, out.len());

    let result = if entry.is_hdd {
        // Hydra Soft mode: split large HDD requests into bounded pieces so an
        // urgent request can take the disk between chunks. Small reads from
        // selected archives can be served from the 16 x 256 KiB RAM read-ahead.
        (|| -> Result<(), HRESULT> {
            let class = current_job_class();
            let arbiter = hdd_arbiter();
            let mut done = 0usize;
            while done < out.len() {
                let chunk_len = hdd_chunk_len(out.len() - done, direct_file.is_some());
                let slice = &mut out[done..done + chunk_len];
                let chunk_offset = request.offset + done as u64;

                if use_readahead && slice.len() <= hdd_read_ahead_max_request() {
                    let cached = hdd_read_ahead()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .try_read_cached(entry.cache_id, chunk_offset, slice);
                    if let Some(count) = cached {
                        stats::ram_readahead_hit(count);
                        if count == 0 {
                            return Err(END_OF_FILE);
                        }
                        done += count;
                        continue;
                    }
                }

                let _guard = arbiter.acquire(class, entry.cache_id, chunk_offset);
                let (read_result, raw_end) = {
                    let mut raw_end = chunk_offset;
                    let mut raw_read = |buffer: &mut [u8], at: u64| {
                        let result = read_file_once(entry, file, direct_file, buffer, at);
                        if let Ok(count) = &result {
                            raw_end = at.saturating_add(*count as u64);
                        }
                        result
                    };
                    let result = if use_readahead && slice.len() <= hdd_read_ahead_max_request() {
                        hdd_read_ahead()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .read_through(entry.cache_id, chunk_offset, slice, &mut raw_read)
                    } else {
                        raw_read(slice, chunk_offset)
                    };
                    (result, raw_end)
                };
                if raw_end > chunk_offset {
                    arbiter.advance_head(entry.cache_id, raw_end);
                }
                drop(_guard);

                match read_result {
                    Ok(0) => return Err(END_OF_FILE),
                    Ok(count) => {
                        done += count;
                        if done < out.len() && arbiter.has_higher_waiter(class) {
                            std::thread::yield_now();
                        }
                    }
                    Err(error) => return Err(from_win32(&error)),
                }
            }
            Ok(())
        })()
    } else {
        let mut done = 0usize;
        loop {
            if done == out.len() {
                break Ok(());
            }
            match read_file_once(entry, file, direct_file, &mut out[done..], request.offset + done as u64) {
                Ok(0) => break Err(END_OF_FILE),
                Ok(count) => done += count,
                Err(error) => break Err(from_win32(&error)),
            }
        }
    };

    if result.is_ok() && predictive_sequence && !out.is_empty() {
        let block_bytes = hdd_read_ahead_block_bytes() as u64;
        let end = request.offset.saturating_add(out.len() as u64);
        let next_base = end.saturating_add(block_bytes - 1) / block_bytes * block_bytes;
        let already_waiting = hdd_arbiter().has_higher_waiter(0);
        if next_base > request.offset && !already_waiting {
            let arbiter = hdd_arbiter();
            let _guard = arbiter.acquire(0, entry.cache_id, next_base);
            let prefetched = hdd_read_ahead()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .prefetch_block(
                    entry.cache_id,
                    next_base,
                    |buffer, at| read_file_once(entry, file, direct_file, buffer, at),
                    |bytes| {
                        if raw_hdd_cache_requested()
                            && let Some(file_id) = entry.id.as_ref()
                        {
                            store::keep_raw_block(file_id, next_base, bytes);
                        }
                    },
                );
            if let Ok(bytes) = prefetched {
                if bytes > 0 {
                    arbiter.advance_head(entry.cache_id, next_base.saturating_add(bytes as u64));
                    stats::predictive_read(bytes);
                }
            } else if let Err(error) = prefetched {
                tracing::debug!(%error, "dstorage: speculative world-range read skipped");
            }
        }
    }

    if let Some(reader) = owned {
        entry.readers.lock().unwrap_or_else(|e| e.into_inner()).push(reader);
    }
    if let Some(reader) = direct_owned {
        if !entry.direct_io_disabled.load(Ordering::Acquire) {
            entry.direct_readers.lock().unwrap_or_else(|e| e.into_inner()).push(reader);
        }
        // If Direct I/O was rejected, drop this unbuffered handle rather than
        // returning it to a pool that would repeatedly issue the same failing I/O.
    }
    result
}

/// Runs `fill` on the destination's first `len` bytes; `fill` returns how
/// many it produced. GPU-visible destinations are host memory like the
/// rest (GPU address = CPU address), so the address is written in place.
/// `into` is where the destination lies, asked at the request's enqueue
/// ([`Command::Read`]). One inside a mip handle's transient buffer
/// (`larp_gpu::mips::read_into`) is the layer's own memory: written
/// there, with nothing announced. One that is a handle, or that runs past
/// such a buffer, is no memory to write: the request fails.
fn into_destination(
    request: &Request,
    into: Option<&Destination>,
    len: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: into the destination");
    match into {
        Some(Destination::Title) => {}
        Some(Destination::Buffer(_)) => {
            // SAFETY: the buffer holds the request's `destination_size`
            // bytes, at least `len`, and the request's hold keeps them until
            // it has run.
            let whole = request.destination_size as usize;
            let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), whole) };
            let written = fill(&mut out[..len])?;
            // Every byte of the destination is written: those the request
            // does not bring are zeros. The buffer's bytes are not zeroed
            // when it is made (`larp_gpu::mips`, a pooled buffer holds an
            // earlier read's), and its detiling reads every byte.
            zero_rest(out, written);
            return Ok(());
        }
        // (None: a page destination, which `execute` fails before.)
        Some(Destination::Refused) | None => return Err(E_INVALIDARG),
    }
    // Opens the guarded blocks. `fill` writes from user mode (a file read is
    // read beside first, see `execute`), so a block guarded again meanwhile
    // faults into the guard instead of failing the write.
    larp_gpu::kernel_write_begins(request.destination as usize, len);
    // SAFETY: the title's destination holds `destination_size` bytes, at
    // least `len`, and nothing else writes it until completion.
    let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
    let done = fill(out);
    // The GPU side is told the bytes changed once they are in: `fill` reads
    // the file and decodes, and told before it a submission or a texture
    // drain that began meanwhile took the destination half written, with
    // nothing to tell it again. (After a failure too: part may be written.)
    larp_gpu::kernel_wrote(request.destination as usize, len);
    done.map(drop)
}

/// Zeroes `out` from `written` on (nothing when the bytes written fill it).
fn zero_rest(out: &mut [u8], written: usize) {
    if let Some(rest) = out.get_mut(written..) {
        rest.fill(0);
    }
}

/// Slots by the 2020 order, which the argument shapes at
/// the title's call sites match (0x18, 0x20, 0x30 and 0x40 are called).
static QUEUE_VTABLE: Methods<12> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<Queue> as *const (),
    release::<Queue> as *const (),
    enqueue_request as *const (), // 0x18
    enqueue_status as *const (),  // 0x20
    missing::<5> as *const (),    // 0x28 (2020: fence signal)
    submit as *const (),          // 0x30
    missing::<7> as *const (),    // 0x38 (2020: cancel by tag)
    close as *const (),           // 0x40
    missing::<9> as *const (),    // 0x48 (2020: error event)
    missing::<10> as *const (),   // 0x50 (2020: error record)
    missing::<11> as *const (),   // 0x58 (2020: queue info)
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![hle_export!(DStorageGetFactory)],
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn hdd_priority_modes_select_the_expected_read_ahead_scope() {
        assert_eq!(HddPrioMode::parse(None), HddPrioMode::Off);
        assert_eq!(HddPrioMode::parse(Some("0")), HddPrioMode::Off);
        assert_eq!(HddPrioMode::parse(Some("soft")), HddPrioMode::Soft);
        assert_eq!(HddPrioMode::parse(Some("2")), HddPrioMode::Soft);
        assert_eq!(HddPrioMode::parse(Some("1")), HddPrioMode::Full);
        assert_eq!(HddPrioMode::parse(Some("full")), HddPrioMode::Full);
        assert!(HddPrioMode::Soft.readahead_for(true));
        assert!(!HddPrioMode::Soft.readahead_for(false));
        assert!(HddPrioMode::Full.readahead_for(true));
        assert!(HddPrioMode::Full.readahead_for(false));
        assert!(!HddPrioMode::Off.readahead_for(true));
    }

    #[test]
    fn direct_io_layout_covers_unaligned_reads_without_overrunning_the_scratch_buffer() {
        assert_eq!(direct_io_layout(0, 4096), Some((0, 4096, 0)));
        assert_eq!(direct_io_layout(4096, 4096), Some((4096, 4096, 0)));
        assert_eq!(direct_io_layout(123, 300), Some((0, 4096, 123)));
        assert_eq!(direct_io_layout(4095, 8192), Some((0, 12288, 4095)));
        assert_eq!(direct_io_layout(0, DIRECT_IO_MAX_READ), Some((0, DIRECT_IO_MAX_READ, 0)));
        assert_eq!(direct_io_layout(1, DIRECT_IO_MAX_READ), None);
        assert_eq!(
            direct_io_layout(u64::MAX, 1),
            Some((u64::MAX - 4095, DIRECT_IO_SECTOR, 4095))
        );
    }

    #[test]
    fn direct_io_rejection_selects_the_buffered_fallback() {
        assert!(direct_io_unsupported(&std::io::Error::from(std::io::ErrorKind::InvalidInput)));
        assert!(direct_io_unsupported(&std::io::Error::from_raw_os_error(50)));
        assert!(direct_io_unsupported(&std::io::Error::from_raw_os_error(87)));
        assert!(!direct_io_unsupported(&std::io::Error::from_raw_os_error(1450)));
    }

    #[test]
    fn reads_refused_for_want_of_a_resource_are_tried_again() {
        assert!(transient(&std::io::Error::from_raw_os_error(1450)));
        assert!(transient(&std::io::Error::from_raw_os_error(1455)));
        assert!(!transient(&std::io::Error::from_raw_os_error(2)));
        assert!(!transient(&std::io::Error::from_raw_os_error(38)));
        assert!(RETRY_WAITS.iter().sum::<u64>() < 2000);
    }

    /// A mip buffer's destination is written whole: what the request does
    /// not bring is zeros, whatever the buffer held before.
    #[test]
    fn the_rest_of_a_buffer_destination_is_zeroed() {
        let mut out = [0xA5u8; 16];
        zero_rest(&mut out, 10);
        assert_eq!(out[..10], [0xA5; 10]);
        assert_eq!(out[10..], [0; 6]);
        let mut full = [0xA5u8; 4];
        zero_rest(&mut full, 4);
        assert_eq!(full, [0xA5; 4]);
        zero_rest(&mut full, 9);
        assert_eq!(full, [0xA5; 4]);
    }

    #[test]
    fn dstorage_workers_are_capped_by_installed_memory() {
        assert_eq!(dstorage_workers_for(Some(15), 16), 4);
        assert_eq!(dstorage_workers_for(Some(16), 16), 4);
        assert_eq!(dstorage_workers_for(Some(17), 16), 6);
        assert_eq!(dstorage_workers_for(Some(23), 16), 6);
        assert_eq!(dstorage_workers_for(Some(24), 16), 6);
        assert_eq!(dstorage_workers_for(Some(25), 16), 12);
        assert_eq!(dstorage_workers_for(Some(31), 24), 12);
        assert_eq!(dstorage_workers_for(Some(32), 16), 12);
        assert_eq!(dstorage_workers_for(Some(33), 32), 16);
        assert_eq!(dstorage_workers_for(Some(63), 32), 16);
        assert_eq!(dstorage_workers_for(Some(64), 32), 16);
        assert_eq!(dstorage_workers_for(Some(65), 32), 24);
        assert_eq!(dstorage_workers_for(Some(128), 32), 24);
        assert_eq!(dstorage_workers_for(None, 12), 8);
        assert_eq!(dstorage_workers_for(Some(32), 4), 4);
        assert_eq!(dstorage_workers_for(Some(16), 0), 1);
    }

    fn test_lanes(staging: u64) -> Lanes {
        Lanes {
            lanes: HashMap::new(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging,
            starved: false,
            blocked: None,
            soft_bg_running: 0,
            soft_c0_running: 0,
            soft_bg_window_start: Instant::now(),
            soft_bg_window_bytes: 0,
            soft_c0_window_bytes: 0,
            clock: [0; 4],
            now: 0,
            lane_now: [0; 4],
        }
    }

    fn test_req(source_size: u32, options: u64) -> Request {
        Request {
            options,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            destination_size: source_size,
            source: std::ptr::null(),
            offset: 0,
            source_size,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    fn push_read(lanes: &mut Lanes, id: u64, source_size: u32) {
        lanes
            .lanes
            .get_mut(&id)
            .unwrap()
            .unsubmitted
            .push(Command::Read(QueuedRequest::new(test_req(source_size, ZLIB)), None));
        lanes.submit(id);
    }

    #[test]
    fn start_bypasses_head_of_line_blocking_across_lanes_and_allows_first_large_request() {
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 8));
        lanes.lanes.insert(2, Lane::new(0, 8));

        // First large request (> staging) is still allowed when staged == 0.
        push_read(&mut lanes, 1, 20 << 20);
        let mut large = lanes.start().expect("first large request allowed");
        assert_eq!(large.lane, 1);
        assert_eq!(lanes.staged, 20 << 20);
        lanes.release_staging(&mut large);
        assert_eq!(lanes.staged, 0);
        assert_eq!(large.staging, 0);
        lanes.finish(&large, Ok(()));
        assert_eq!(lanes.staged, 0);

        // Hold 10 MiB in flight; high-priority lane 1 wants 12 MiB (doesn't fit),
        // normal-priority lane 2 wants 4 MiB (fits) -> lane 2 starts instead of HoL blocking.
        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB request fits");
        assert_eq!(lanes.staged, 10 << 20);

        push_read(&mut lanes, 1, 12 << 20);
        push_read(&mut lanes, 2, 4 << 20);

        let small = lanes.start().expect("smaller lane 2 request bypasses HoL");
        assert_eq!(small.lane, 2);
        assert_eq!(lanes.staged, 14 << 20);
        assert!(!lanes.starved);

        // Now only lane 1's 12 MiB remains and doesn't fit -> starved.
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&hold, Ok(()));
        lanes.finish(&small, Ok(()));
        assert_eq!(lanes.staged, 0);
        let now_fits = lanes.start().expect("lane 1 fits once staging freed");
        assert_eq!(now_fits.lane, 1);
        lanes.finish(&now_fits, Ok(()));
    }

    #[test]
    fn start_prevents_hol_starvation_under_sustained_small_requests() {
        // 1. Sustained stream of small requests while a holding job keeps staging > 0.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB hold starts");
        assert_eq!(lanes.staged, 10 << 20);

        push_read(&mut lanes, 1, 12 << 20);
        for _ in 0..8 {
            push_read(&mut lanes, 2, 2 << 20);
        }

        let mut bypasses = 0usize;
        for _ in 0..(MAX_HOL_BYPASS + 4) {
            if let Some(job) = lanes.start() {
                assert_eq!(job.lane, 2, "only small fitting requests may bypass hold");
                bypasses += 1;
                lanes.finish(&job, Ok(()));
                push_read(&mut lanes, 2, 2 << 20);
            } else {
                assert!(lanes.starved);
                break;
            }
        }
        assert_eq!(bypasses, MAX_HOL_BYPASS);

        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 0);
        let large = lanes
            .start()
            .expect("blocked large winner starts immediately after drain");
        assert_eq!(large.lane, 1);
        assert_eq!(large.staging, 12 << 20);
        lanes.finish(&large, Ok(()));

        // 2. Partial drain where hold finishes while a 6 MiB bypass stays in flight:
        //    subsequent 6 MiB requests cannot keep staged >= 6 MiB forever.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 8 << 20);
        let hold = lanes.start().expect("8 MiB hold starts");
        push_read(&mut lanes, 1, 12 << 20);
        push_read(&mut lanes, 2, 6 << 20);
        push_read(&mut lanes, 2, 6 << 20);

        let mut in_flight = lanes.start().expect("first 6 MiB bypasses hold");
        assert_eq!(in_flight.lane, 2);
        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 6 << 20);

        let mut total_bypasses = 1usize;
        for _ in 0..MAX_HOL_BYPASS {
            push_read(&mut lanes, 2, 6 << 20);
            if let Some(next) = lanes.start() {
                assert_eq!(next.lane, 2);
                total_bypasses += 1;
                lanes.finish(&in_flight, Ok(()));
                in_flight = next;
            } else {
                assert!(lanes.starved);
                break;
            }
        }
        assert_eq!(total_bypasses, MAX_HOL_BYPASS);
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&in_flight, Ok(()));
        assert_eq!(lanes.staged, 0);
        let large = lanes
            .start()
            .expect("12 MiB winner starts once remaining bypass drains");
        assert_eq!(large.lane, 1);
        lanes.finish(&large, Ok(()));

        // 3. Oversized winner (> staging) still starts at staged == 0 even with small stream.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB hold starts");
        push_read(&mut lanes, 1, 20 << 20);
        for _ in 0..8 {
            push_read(&mut lanes, 2, 2 << 20);
        }

        for _ in 0..MAX_HOL_BYPASS {
            let job = lanes.start().expect("bypass within budget");
            assert_eq!(job.lane, 2);
            lanes.finish(&job, Ok(()));
            push_read(&mut lanes, 2, 2 << 20);
        }
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 0);
        let oversized = lanes
            .start()
            .expect("oversized request starts when staged == 0");
        assert_eq!(oversized.lane, 1);
        assert_eq!(lanes.staged, 20 << 20);
        lanes.finish(&oversized, Ok(()));

        let resumed = lanes
            .start()
            .expect("small stream resumes once oversized finishes");
        assert_eq!(resumed.lane, 2);
        lanes.finish(&resumed, Ok(()));
    }
}


#[cfg(test)]
mod camera_velocity_streaming_tests {
    use super::*;

    #[test]
    fn hdd_chunk_size_respects_direct_io_alignment_limit() {
        assert_eq!(hdd_chunk_len(4 << 20, false), hdd_preempt_chunk_bytes());
        let configured = hdd_preempt_chunk_bytes();
        assert!(hdd_chunk_len(4 << 20, true) <= DIRECT_IO_MAX_READ - DIRECT_IO_SECTOR);
        assert_eq!(hdd_chunk_len(1024, true), 1024);
        assert_eq!(configured >= 64 * 1024, true);
    }

    #[test]
    fn sequential_tracker_keeps_independent_archive_sequences() {
        let mut tracker = HddReadAhead {
            slots: Vec::new(),
            sequences: Vec::with_capacity(32),
            tick: 0,
        };
        assert!(!tracker.observe_sequential(11, 0, 4096));
        assert!(!tracker.observe_sequential(22, 0, 4096));
        assert!(!tracker.observe_sequential(11, 4096, 4096));
        assert!(!tracker.observe_sequential(22, 4096, 4096));
        assert!(tracker.observe_sequential(11, 8192, 4096));
        assert!(tracker.observe_sequential(22, 8192, 4096));
    }

    #[test]
    fn classifies_gameplay_and_background_archives() {
        assert_eq!(stream_class_for_path(r"D:\game\x64\audio.rpf"), 0);
        assert_eq!(stream_class_for_path(r"D:\game\x64\movies.rpf"), 0);
        assert_eq!(stream_class_for_path(r"D:\game\x64\levels.rpf"), 2);
        assert_eq!(stream_class_for_path(r"D:\game\x64\collision\city.ybn"), 2);
        assert_eq!(stream_class_for_path(r"D:\game\buildings\downtown.ymap"), 2);
        assert_eq!(stream_class_for_path(r"D:\game\buildings\downtown.ydr"), 2);
        assert_eq!(stream_class_for_path(r"D:\game\x64\models\car.yft"), 1);
        assert_eq!(stream_class_for_path(r"D:\game\x64\textures\city.ytd"), 1);
        assert_eq!(stream_class_for_path(r"D:\game\x64\anim\ped.ycd"), 1);
        assert_eq!(stream_class_for_path(r"D:\game\x64\props.ttpf"), 1);
        assert!(is_soft_readahead_path(r"D:\game\roads\main.ybn"));
        assert!(is_soft_readahead_path(r"D:\game\buildings\downtown.ymap"));
        assert!(is_soft_readahead_path(r"D:\game\x64\models.rpf"));
        assert!(is_soft_readahead_path(r"D:\game\x64\textures\city.ytd"));
        assert!(is_soft_readahead_path(r"D:\game\x64\anim\ped.ycd"));
        assert!(!is_soft_readahead_path(r"D:\game\x64\audio.rpf"));
        assert!(!is_soft_readahead_path(r"D:\game\x64\sfx.rpf"));
    }

    #[test]
    fn fast_camera_motion_demotes_background_but_not_world_data() {
        assert_eq!(effective_request_class(3, Some(0), true, true, 0.0, 0.0, 10), 1);
        assert_eq!(effective_request_class(3, Some(0), true, false, 0.0, 0.0, 10), 0);
        assert_eq!(effective_request_class(3, Some(0), true, true, 12.0, 8.0, 10), 0);
        assert_eq!(effective_request_class(3, Some(0), true, true, 0.0, 0.0, 65), 0);
        assert_eq!(effective_request_class(3, Some(2), true, false, 20.0, 24.0, 100), 3);
        assert_eq!(effective_request_class(3, Some(2), false, false, 20.0, 24.0, 100), 1);
        assert_eq!(effective_request_class(3, None, true, false, 20.0, 24.0, 100), 3);
        assert_eq!(effective_request_class(3, Some(2), false, false, 0.0, 0.0, 0), 3);
    }

    #[test]
    fn camera_velocity_tracker_resets_on_first_sample_and_teleport() {
        let mut tracker = CameraVelocityTracker::default();
        let now = Instant::now();
        assert_eq!(tracker.update([0.0, 0.0, 0.0], now), (0.0, 0.0));
        let _ = tracker.update([0.5, 0.0, 0.0], now + std::time::Duration::from_millis(16));
        let reset = tracker.update(
            [500.0, 0.0, 0.0],
            now + std::time::Duration::from_millis(32),
        );
        assert_eq!(reset, (0.0, 0.0));
    }
}
