//! Camera-velocity texture prefetch, gated by host and streaming-pool headroom.
//!
//! The title's pager remains authoritative. This module only biases the existing
//! texture-band choice outward while memory is healthy; it never allocates pool pages.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

const MIB: u64 = 1 << 20;
const CAMERA_INTERVAL_US: u64 = 16_000;
const HEADROOM_INTERVAL_US: u64 = 250_000;

static CAMERA_SAMPLE_AT_US: AtomicU64 = AtomicU64::new(0);
static CAMERA_SPEED_BITS: AtomicU32 = AtomicU32::new(0);
static CAMERA_LOOKAHEAD_BITS: AtomicU32 = AtomicU32::new(0);
static HEADROOM_AT_US: AtomicU64 = AtomicU64::new(0);
static HEADROOM_TIER: AtomicU32 = AtomicU32::new(1);
static CLOCK_ORIGIN: OnceLock<Instant> = OnceLock::new();

/// Predictive texture streaming is enabled by default in this HDD-tuned build.
/// Set LARP_STREAM_PREFETCH=0 to restore the title's original texture distances.
pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let on = !matches!(
            std::env::var("LARP_STREAM_PREFETCH")
                .ok()
                .map(|v| v.trim().to_ascii_lowercase())
                .as_deref(),
            Some("0" | "off" | "false" | "no")
        );
        tracing::info!(enabled = on, "stream prefetch (LARP_STREAM_PREFETCH)");
        on
    })
}

/// EMA camera velocity tracker matching Hydra's dead-zone and teleport reset.
#[derive(Clone, Copy, Debug)]
pub struct CameraVelocityTracker {
    previous: Option<[f32; 3]>,
    velocity_ema: [f32; 3],
    speed_mps: f32,
    lookahead_m: f32,
}

impl Default for CameraVelocityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CameraVelocityTracker {
    pub const TELEPORT_DISTANCE_M: f32 = 150.0;
    pub const EMA_ALPHA: f32 = 0.35;
    pub const MIN_SPEED_MPS: f32 = 8.0;
    pub const LOOKAHEAD_SECONDS: f32 = 2.0;
    pub const MAX_LOOKAHEAD_M: f32 = 110.0;

    pub const fn new() -> Self {
        Self {
            previous: None,
            velocity_ema: [0.0; 3],
            speed_mps: 0.0,
            lookahead_m: 0.0,
        }
    }

    pub fn update(&mut self, position: [f32; 3], dt_seconds: f32) -> (f32, f32) {
        if !position.iter().all(|v| v.is_finite())
            || !dt_seconds.is_finite()
            || dt_seconds <= 1.0e-4
        {
            return (self.speed_mps, self.lookahead_m);
        }
        let Some(previous) = self.previous else {
            self.previous = Some(position);
            return (0.0, 0.0);
        };
        let delta = [
            position[0] - previous[0],
            position[1] - previous[1],
            position[2] - previous[2],
        ];
        self.previous = Some(position);
        let distance =
            (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
        if distance > Self::TELEPORT_DISTANCE_M {
            self.velocity_ema = [0.0; 3];
            self.speed_mps = 0.0;
            self.lookahead_m = 0.0;
            return (0.0, 0.0);
        }
        let raw = [
            delta[0] / dt_seconds,
            delta[1] / dt_seconds,
            delta[2] / dt_seconds,
        ];
        let alpha = Self::EMA_ALPHA;
        let keep = 1.0 - alpha;
        self.velocity_ema = [
            alpha * raw[0] + keep * self.velocity_ema[0],
            alpha * raw[1] + keep * self.velocity_ema[1],
            alpha * raw[2] + keep * self.velocity_ema[2],
        ];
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
        self.speed_mps = speed;
        self.lookahead_m = lookahead;
        (speed, lookahead)
    }
}

/// Limits camera memory reads to one sample about every 16 ms. Called by the
/// existing texture-band hook, which can run hundreds of times per frame.
pub fn camera_sample_due() -> bool {
    if !enabled() {
        return false;
    }
    let now = CLOCK_ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_micros() as u64;
    loop {
        let previous = CAMERA_SAMPLE_AT_US.load(Ordering::Relaxed);
        if previous != 0 && now.saturating_sub(previous) < CAMERA_INTERVAL_US {
            return false;
        }
        if CAMERA_SAMPLE_AT_US
            .compare_exchange(previous, now.max(1), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return true;
        }
    }
}

static CAMERA_TRACKER: std::sync::Mutex<(Option<Instant>, CameraVelocityTracker)> =
    std::sync::Mutex::new((None, CameraVelocityTracker::new()));

/// Publishes the current world-space camera position to the EMA tracker.
pub fn note_camera_pose(position: [f32; 3]) {
    if !enabled() || !position.iter().all(|v| v.is_finite()) {
        return;
    }
    let Ok(mut state) = CAMERA_TRACKER.try_lock() else {
        return;
    };
    let now = Instant::now();
    let dt = state
        .0
        .map_or(0.033, |previous| now.saturating_duration_since(previous).as_secs_f32());
    state.0 = Some(now);
    let (speed, lookahead) = state.1.update(position, dt.max(0.001));
    CAMERA_SPEED_BITS.store(speed.to_bits(), Ordering::Relaxed);
    CAMERA_LOOKAHEAD_BITS.store(lookahead.to_bits(), Ordering::Relaxed);
}

/// Latest lock-free EMA camera speed in metres per second.
pub fn camera_speed_mps() -> f32 {
    f32::from_bits(CAMERA_SPEED_BITS.load(Ordering::Relaxed))
}

/// Latest lock-free forward lookahead estimate in metres, capped at 110 m.
pub fn camera_lookahead_m() -> f32 {
    f32::from_bits(CAMERA_LOOKAHEAD_BITS.load(Ordering::Relaxed))
}

/// Returns 2=Green, 1=Yellow, or 0=Red based on VRAM, physical RAM and the
/// title's actual Streaming Pool counters. Unknown pool telemetry is Yellow.
pub fn compute_headroom_tier(
    vram_used: u64,
    vram_budget: u64,
    free_ram: u64,
    pool_used: u64,
    pool_budget: u64,
    starvation_latch: u8,
) -> u8 {
    if starvation_latch != 0 {
        return 0;
    }
    if free_ram > 0 && free_ram < 1536 * MIB {
        return 0;
    }
    if vram_budget > 0 && vram_used.saturating_add(768 * MIB) >= vram_budget {
        return 0;
    }
    if pool_budget > 0 && pool_used.saturating_mul(10) >= pool_budget.saturating_mul(9) {
        return 0;
    }
    let ram_green = free_ram == 0 || free_ram >= 2048 * MIB;
    let vram_green = vram_budget == 0 || vram_used.saturating_add(1536 * MIB) < vram_budget;
    let pool_green =
        pool_budget == 0 || pool_used.saturating_mul(10) < pool_budget.saturating_mul(8);
    if ram_green && vram_green && pool_green {
        2
    } else {
        1
    }
}

fn sample_headroom_tier() -> u8 {
    let Some((pool_used, pool_budget, starved)) = crate::pager::stream_pool_snapshot() else {
        return 1;
    };
    let (vram_budget, vram_used) = crate::host::host()
        .and_then(|host| host.video_memory())
        .map_or((0, 0), |[budget, used, ..]| (budget, used));
    let free_ram = crate::host::available_physical_ram().unwrap_or(0);
    compute_headroom_tier(
        vram_used,
        vram_budget,
        free_ram,
        pool_used,
        pool_budget,
        starved,
    )
}

fn headroom_tier() -> u8 {
    if !enabled() {
        return 0;
    }
    let now = CLOCK_ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_micros() as u64;
    let previous = HEADROOM_AT_US.load(Ordering::Relaxed);
    if previous != 0 && now.saturating_sub(previous) < HEADROOM_INTERVAL_US {
        return HEADROOM_TIER.load(Ordering::Relaxed) as u8;
    }
    if HEADROOM_AT_US
        .compare_exchange(previous, now.max(1), Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        let tier = sample_headroom_tier();
        HEADROOM_TIER.store(u32::from(tier), Ordering::Relaxed);
        tier
    } else {
        HEADROOM_TIER.load(Ordering::Relaxed) as u8
    }
}

/// Multiplier for the title's squared-distance texture bands. On a healthy
/// system it progressively requests texture mips farther out as the camera
/// moves faster. Yellow/Red headroom restores the exact stock distance.
pub fn texture_distance_scale() -> f32 {
    if headroom_tier() < 2 {
        return 1.0;
    }
    let speed = camera_speed_mps();
    if !speed.is_finite() || speed < CameraVelocityTracker::MIN_SPEED_MPS {
        return 1.0;
    }
    let progress = ((speed - CameraVelocityTracker::MIN_SPEED_MPS) / 30.0).clamp(0.0, 1.0);
    1.0 - 0.25 * progress
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_velocity_ema_deadzone_and_teleport_reset() {
        let mut tracker = CameraVelocityTracker::new();
        assert_eq!(tracker.update([0.0, 0.0, 0.0], 0.033), (0.0, 0.0));
        let (slow, lookahead) = tracker.update([0.3, 0.0, 0.0], 0.1);
        assert!(slow < 8.0 && lookahead == 0.0);
        let (fast, lookahead) = tracker.update([4.1, 0.0, 0.0], 0.1);
        assert!(fast > 8.0 && lookahead > 0.0);
        assert!(lookahead <= CameraVelocityTracker::MAX_LOOKAHEAD_M);
        assert_eq!(tracker.update([500.0, 0.0, 0.0], 0.1), (0.0, 0.0));
    }

    #[test]
    fn headroom_tiers_guard_ram_vram_pool_and_starvation() {
        assert_eq!(
            compute_headroom_tier(8000 * MIB, 11345 * MIB, 4096 * MIB, 2500 * MIB, 4000 * MIB, 0),
            2
        );
        assert_eq!(
            compute_headroom_tier(10000 * MIB, 11345 * MIB, 4096 * MIB, 2500 * MIB, 4000 * MIB, 0),
            1
        );
        assert_eq!(
            compute_headroom_tier(8000 * MIB, 11345 * MIB, 1600 * MIB, 2500 * MIB, 4000 * MIB, 0),
            1
        );
        assert_eq!(
            compute_headroom_tier(8000 * MIB, 11345 * MIB, 1024 * MIB, 2500 * MIB, 4000 * MIB, 0),
            0
        );
        assert_eq!(
            compute_headroom_tier(8000 * MIB, 11345 * MIB, 4096 * MIB, 3600 * MIB, 4000 * MIB, 0),
            0
        );
        assert_eq!(
            compute_headroom_tier(8000 * MIB, 11345 * MIB, 4096 * MIB, 2500 * MIB, 4000 * MIB, 1),
            0
        );
    }

    #[test]
    fn distance_scale_is_bounded_and_fails_safe() {
        assert_eq!(distance_scale_for(0.0, 2), 1.0);
        assert_eq!(distance_scale_for(7.9, 2), 1.0);
        assert_eq!(distance_scale_for(38.0, 1), 1.0);
        assert_eq!(distance_scale_for(38.0, 0), 1.0);
        assert!((distance_scale_for(38.0, 2) - 0.75).abs() < f32::EPSILON);
    }

    fn distance_scale_for(speed: f32, tier: u8) -> f32 {
        if tier < 2 || !speed.is_finite() || speed < CameraVelocityTracker::MIN_SPEED_MPS {
            return 1.0;
        }
        let progress = ((speed - CameraVelocityTracker::MIN_SPEED_MPS) / 30.0).clamp(0.0, 1.0);
        1.0 - 0.25 * progress
    }
}
