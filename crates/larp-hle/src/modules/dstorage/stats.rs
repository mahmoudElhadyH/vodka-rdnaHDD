//! Diagnostics builds: what the storage requests are and where their time
//! goes, printed with the GPU side's report every five seconds
//! (`larp_gpu::on_report`). Requests by kind (zlib, BCPack by BC format,
//! both, plain) with their destination bytes, destination sizes, the
//! sources (file or memory), each request's time by phase (exclusive:
//! the phase a stretch is in when it ends is charged it alone), the waits
//! (in the queue before a worker takes the request; from the title's
//! Submit to the status entry it polls), the queue's depth, the staging
//! refusals and the decoded-result store's counts. Detailed per-phase
//! diagnostics remain diagnostics-only; a low-overhead streaming summary
//! is also emitted in ordinary release builds.

use std::sync::atomic::{AtomicU64, Ordering as MetricOrdering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static HDD_READ_BYTES: AtomicU64 = AtomicU64::new(0);
static HDD_READ_NS: AtomicU64 = AtomicU64::new(0);
static HDD_READ_OPS: AtomicU64 = AtomicU64::new(0);
static RAM_AHEAD_HITS: AtomicU64 = AtomicU64::new(0);
static RAM_AHEAD_BYTES: AtomicU64 = AtomicU64::new(0);
static SSD_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static SSD_CACHE_MISSES: AtomicU64 = AtomicU64::new(0);
static PREDICTIVE_READ_BYTES: AtomicU64 = AtomicU64::new(0);
static PREDICTIVE_READ_OPS: AtomicU64 = AtomicU64::new(0);
static WORLD_REQUESTS: AtomicU64 = AtomicU64::new(0);
static NORMAL_REQUESTS: AtomicU64 = AtomicU64::new(0);
static BACKGROUND_REQUESTS: AtomicU64 = AtomicU64::new(0);
static STREAM_REPORT_AT: Mutex<Option<Instant>> = Mutex::new(None);

pub(crate) fn hdd_read(bytes: usize, elapsed: Duration) {
    if bytes == 0 { return; }
    HDD_READ_BYTES.fetch_add(bytes as u64, MetricOrdering::Relaxed);
    HDD_READ_NS.fetch_add(elapsed.as_nanos().min(u128::from(u64::MAX)) as u64, MetricOrdering::Relaxed);
    HDD_READ_OPS.fetch_add(1, MetricOrdering::Relaxed);
}

pub(crate) fn ram_readahead_hit(bytes: usize) {
    if bytes == 0 { return; }
    RAM_AHEAD_HITS.fetch_add(1, MetricOrdering::Relaxed);
    RAM_AHEAD_BYTES.fetch_add(bytes as u64, MetricOrdering::Relaxed);
}

pub(crate) fn ssd_cache_hit(bytes: usize) {
    SSD_CACHE_HITS.fetch_add(1, MetricOrdering::Relaxed);
    let _ = bytes;
}

pub(crate) fn ssd_cache_miss() {
    SSD_CACHE_MISSES.fetch_add(1, MetricOrdering::Relaxed);
}

pub(crate) fn predictive_read(bytes: usize) {
    if bytes == 0 { return; }
    PREDICTIVE_READ_BYTES.fetch_add(bytes as u64, MetricOrdering::Relaxed);
    PREDICTIVE_READ_OPS.fetch_add(1, MetricOrdering::Relaxed);
}

pub(crate) fn submitted(class: Option<u8>) {
    match class {
        Some(2) => { WORLD_REQUESTS.fetch_add(1, MetricOrdering::Relaxed); }
        Some(0) => { BACKGROUND_REQUESTS.fetch_add(1, MetricOrdering::Relaxed); }
        _ => { NORMAL_REQUESTS.fetch_add(1, MetricOrdering::Relaxed); }
    }
}

fn take_metric(counter: &AtomicU64) -> u64 {
    counter.swap(0, MetricOrdering::Relaxed)
}

/// Machine-readable, low-overhead storage snapshot for the launcher.
pub(crate) fn report_stream(
    waiting: usize,
    running: usize,
    camera_speed: f32,
    camera_lookahead: f32,
    camera_target: [f32; 3],
) {
    let now = Instant::now();
    let seconds = {
        let mut last = STREAM_REPORT_AT.lock().unwrap_or_else(|e| e.into_inner());
        last.replace(now).map_or(5.0, |at| now.duration_since(at).as_secs_f64().max(0.001))
    };
    let hdd_bytes = take_metric(&HDD_READ_BYTES);
    let hdd_ns = take_metric(&HDD_READ_NS);
    let hdd_ops = take_metric(&HDD_READ_OPS);
    let ram_hits = take_metric(&RAM_AHEAD_HITS);
    let ram_bytes = take_metric(&RAM_AHEAD_BYTES);
    let ssd_hits = take_metric(&SSD_CACHE_HITS);
    let ssd_misses = take_metric(&SSD_CACHE_MISSES);
    let predictive_bytes = take_metric(&PREDICTIVE_READ_BYTES);
    let predictive_ops = take_metric(&PREDICTIVE_READ_OPS);
    let world = take_metric(&WORLD_REQUESTS);
    let normal = take_metric(&NORMAL_REQUESTS);
    let background = take_metric(&BACKGROUND_REQUESTS);
    let hdd_mbps = hdd_bytes as f64 / 1_000_000.0 / seconds;
    let hdd_ms = if hdd_ops == 0 { 0.0 } else { hdd_ns as f64 / 1_000_000.0 / hdd_ops as f64 };
    tracing::info!(
        "VODKA_STREAM seconds={seconds:.2} hdd_mbps={hdd_mbps:.2} hdd_ms={hdd_ms:.2} hdd_ops={hdd_ops}          ram_hits={ram_hits} ram_hit_mb={:.2} ssd_hits={ssd_hits} ssd_misses={ssd_misses}          prefetch_ops={predictive_ops} prefetch_mb={:.2} world={world} normal={normal} background={background}          waiting={waiting} running={running} cam_speed={camera_speed:.1} lookahead={camera_lookahead:.1}          target_x={:.1} target_y={:.1} target_z={:.1}",
        ram_bytes as f64 / 1_000_000.0,
        predictive_bytes as f64 / 1_000_000.0,
        camera_target[0], camera_target[1], camera_target[2],
    );
}

/// Where a worker's time goes while it runs a request.
#[derive(Clone, Copy)]
pub(super) enum Phase {
    /// Reading the source file (or a memory source into a buffer).
    Read,
    Inflate,
    /// BCPack.
    Unpack,
    /// Writing the destination: everything in `into_destination` outside
    /// the decode it runs (page arrays, views, a buffer's copy).
    Write,
    /// Looking up and reading the decoded-result store, and copying a
    /// decoded result for it.
    Store,
}

/// How a request was served.
#[derive(Clone, Copy)]
pub(super) enum Served {
    /// No decoding: read (or copied) into the destination.
    Plain,
    /// Inflated and/or unpacked.
    Decoded,
    /// Its decoded bytes came from the store.
    Stored,
    Failed,
}

#[cfg(feature = "diagnostics")]
pub(super) use on::*;

#[cfg(not(feature = "diagnostics"))]
pub(super) use off::*;

#[cfg(not(feature = "diagnostics"))]
mod off {
    use super::{Phase, Served};

    /// When a request or status entry was submitted (nothing kept).
    #[derive(Clone, Copy)]
    pub(crate) struct Stamp;

    impl Stamp {
        pub(crate) fn now() -> Stamp {
            Stamp
        }
    }

    pub(crate) fn timed<T>(_: Phase, f: impl FnOnce() -> T) -> T {
        f()
    }
    pub(crate) fn started(_: Stamp) {}
    pub(crate) fn finished(_: &super::super::Request, _: Served) {}
    pub(crate) fn status_written(_: Stamp) {}
    pub(crate) fn depth(_: usize) {}
    pub(crate) fn refused() {}
}

#[cfg(feature = "diagnostics")]
mod on {
    use std::cell::Cell;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::Instant;

    use super::super::{BCPACK, MEMORY_SOURCE, Request, ZLIB, store};
    use super::{Phase, Served};

    /// When a request or status entry was submitted.
    #[derive(Clone, Copy)]
    pub(crate) struct Stamp(Instant);

    impl Stamp {
        pub(crate) fn now() -> Stamp {
            Stamp(Instant::now())
        }
    }

    const PHASES: usize = 5;
    /// Plain, decoded, stored (failed requests are counted, not timed).
    const SERVED: usize = 3;
    /// Kinds: plain, zlib, BCPack by BC format (2 + format), zlib then
    /// BCPack (18 + format).
    const KINDS: usize = 34;
    /// Destination sizes: up to 4 KiB, 16, 64, 256 KiB, 1, 4, 16 MiB, more.
    const SIZES: usize = 8;

    static REQUESTS: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
    static BYTES: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
    static BY_SIZE: [AtomicU64; SIZES] = [const { AtomicU64::new(0) }; SIZES];
    /// File and memory sources.
    static SOURCES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    static FAILED: AtomicU64 = AtomicU64::new(0);
    static SERVED_N: [AtomicU64; SERVED] = [const { AtomicU64::new(0) }; SERVED];
    static SERVED_BYTES: [AtomicU64; SERVED] = [const { AtomicU64::new(0) }; SERVED];
    static PHASE_NS: [[AtomicU64; PHASES]; SERVED] =
        [const { [const { AtomicU64::new(0) }; PHASES] }; SERVED];
    static REFUSED: AtomicU64 = AtomicU64::new(0);
    static DEPTH: AtomicU64 = AtomicU64::new(0);
    /// Microseconds: each request's wait in the queue, each status entry's
    /// from its Submit.
    static QUEUE_US: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    static STATUS_US: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    static SINCE: Mutex<Option<Instant>> = Mutex::new(None);

    thread_local! {
        /// The phase this worker is in and since when, and the nanoseconds
        /// charged to each phase of its request so far.
        static NOW: Cell<(Option<Phase>, Option<Instant>)> = const { Cell::new((None, None)) };
        static SPENT: Cell<[u64; PHASES]> = const { Cell::new([0; PHASES]) };
    }

    /// Charges the stretch since the last boundary to the phase it was in;
    /// `next` is the phase from now.
    fn boundary(next: Option<Phase>) -> Option<Phase> {
        let now = Instant::now();
        let (phase, since) = NOW.get();
        if let (Some(phase), Some(since)) = (phase, since) {
            let mut spent = SPENT.get();
            spent[phase as usize] += now.duration_since(since).as_nanos() as u64;
            SPENT.set(spent);
        }
        NOW.set((next, Some(now)));
        phase
    }

    /// Runs `f` in `phase`; a phase inside it takes its own stretch.
    pub(crate) fn timed<T>(phase: Phase, f: impl FnOnce() -> T) -> T {
        let outer = boundary(Some(phase));
        let result = f();
        boundary(outer);
        result
    }

    /// A worker takes a request submitted at `queued`.
    pub(crate) fn started(queued: Stamp) {
        push(&QUEUE_US, queued.0.elapsed().as_micros());
        SINCE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Instant::now);
    }

    fn push(list: &Mutex<Vec<u32>>, us: u128) {
        list.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(us.min(u128::from(u32::MAX)) as u32);
    }

    /// A worker has run `request`.
    pub(crate) fn finished(request: &Request, served: Served) {
        boundary(None);
        let spent = SPENT.replace([0; PHASES]);
        let options = request.options;
        let bc = ((options & BCPACK) >> 1) as usize;
        let kind = match (options & ZLIB != 0, bc) {
            (false, 0) => 0,
            (true, 0) => 1,
            (false, bc) => 2 + bc,
            (true, bc) => 18 + bc,
        };
        let bytes = u64::from(request.destination_size);
        REQUESTS[kind].fetch_add(1, Relaxed);
        BYTES[kind].fetch_add(bytes, Relaxed);
        let size = (bytes.saturating_sub(1).max(1).ilog2().saturating_sub(10) as usize / 2).min(SIZES - 1);
        BY_SIZE[size].fetch_add(1, Relaxed);
        SOURCES[usize::from(options & MEMORY_SOURCE != 0)].fetch_add(1, Relaxed);
        let served = match served {
            Served::Plain => 0,
            Served::Decoded => 1,
            Served::Stored => 2,
            Served::Failed => {
                FAILED.fetch_add(1, Relaxed);
                return;
            }
        };
        SERVED_N[served].fetch_add(1, Relaxed);
        SERVED_BYTES[served].fetch_add(bytes, Relaxed);
        for (sum, ns) in PHASE_NS[served].iter().zip(spent) {
            sum.fetch_add(ns, Relaxed);
        }
    }

    pub(crate) fn status_written(submitted: Stamp) {
        push(&STATUS_US, submitted.0.elapsed().as_micros());
    }

    /// Requests waiting for a worker after a submission.
    pub(crate) fn depth(waiting: usize) {
        DEPTH.fetch_max(waiting as u64, Relaxed);
    }

    /// A start waited for staging space.
    pub(crate) fn refused() {
        REFUSED.fetch_add(1, Relaxed);
    }

    fn take(a: &AtomicU64) -> u64 {
        a.swap(0, Relaxed)
    }

    fn mb(bytes: u64) -> f64 {
        bytes as f64 / 1e6
    }

    /// Median, 99th percentile and worst, in ms, and how many.
    fn spread(list: &Mutex<Vec<u32>>) -> String {
        let mut us = std::mem::take(&mut *list.lock().unwrap_or_else(|e| e.into_inner()));
        if us.is_empty() {
            return "none".into();
        }
        us.sort_unstable();
        let at = |q: f64| f64::from(us[((us.len() - 1) as f64 * q) as usize]) / 1e3;
        format!(
            "median {:.2} ms, 99% {:.1}, worst {:.1} ({})",
            at(0.5),
            at(0.99),
            at(1.0),
            us.len()
        )
    }

    /// The lines, every five seconds while requests run. An interval
    /// starts at the first request after an idle one, else at the last
    /// report.
    pub(crate) fn report() {
        let mut interval = SINCE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(since) = interval.take() else {
            return;
        };
        let requests: [u64; KINDS] = std::array::from_fn(|k| take(&REQUESTS[k]));
        if requests.iter().sum::<u64>() > 0 {
            *interval = Some(Instant::now());
        }
        drop(interval);
        let seconds = since.elapsed().as_secs_f64();
        let bytes: [u64; KINDS] = std::array::from_fn(|k| take(&BYTES[k]));
        let name = |k: usize| match k {
            0 => "plain".to_string(),
            1 => "zlib".to_string(),
            2..18 => format!("BC{}", k - 2),
            _ => format!("zlib+BC{}", k - 18),
        };
        let kinds: Vec<String> = (0..KINDS)
            .filter(|&k| requests[k] > 0)
            .map(|k| format!("{} {} ({:.1} MB)", name(k), requests[k], mb(bytes[k])))
            .collect();
        let sources = SOURCES.each_ref().map(take);
        tracing::debug!(
            "dstorage requests, last {seconds:.1} s: {} ({:.1} MB of destination; file sources {}, memory {}), \
             failed {}; by kind: {}",
            requests.iter().sum::<u64>(),
            mb(bytes.iter().sum()),
            sources[0],
            sources[1],
            take(&FAILED),
            kinds.join(", ")
        );
        let sizes = BY_SIZE.each_ref().map(take);
        tracing::debug!(
            "dstorage destination sizes: to 4 KiB {}, 4-16 KiB {}, 16-64 KiB {}, 64-256 KiB {}, 256 KiB-1 MiB {}, \
             1-4 MiB {}, 4-16 MiB {}, over 16 MiB {}",
            sizes[0], sizes[1], sizes[2], sizes[3], sizes[4], sizes[5], sizes[6], sizes[7]
        );
        let mut busy = 0;
        let served: Vec<String> = ["plain", "decoded", "from the store"]
            .iter()
            .enumerate()
            .map(|(s, what)| {
                let n = take(&SERVED_N[s]);
                let b = take(&SERVED_BYTES[s]);
                let ns = PHASE_NS[s].each_ref().map(take);
                busy += ns.iter().sum::<u64>();
                let per = |p: usize| ns[p] as f64 / 1e6 / n.max(1) as f64;
                format!(
                    "{what} {n} ({:.1} MB): read {:.2}, inflate {:.2}, unpack {:.2}, write {:.2}, store {:.2} \
                     ({:.1} s in all)",
                    mb(b),
                    per(0),
                    per(1),
                    per(2),
                    per(3),
                    per(4),
                    ns.iter().sum::<u64>() as f64 / 1e9
                )
            })
            .collect();
        tracing::debug!(
            "dstorage time per request, ms by phase (workers busy on average {:.2}): {}",
            busy as f64 / 1e9 / seconds,
            served.join("; ")
        );
        let (waiting, running) = super::super::depth_now();
        tracing::debug!(
            "dstorage waits: in the queue {}; Submit to status entry {}; queue now {waiting} waiting, {running} \
             running, most waiting after a Submit {}; staging refusals {}",
            spread(&QUEUE_US),
            spread(&STATUS_US),
            take(&DEPTH),
            take(&REFUSED)
        );
        store::report();
    }
}
