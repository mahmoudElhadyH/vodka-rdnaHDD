# RDNA HDD Edition: integration and validation plan

This branch is based on `v1.3.0-hdd-predictive-streaming`. It deliberately does not merge the older `hydra-hdd-tuning` branch wholesale: the branches diverged, and the newer branch already contains a broader DirectStorage scheduler, launcher controls, raw-read caching, read-ahead, and optional unbuffered I/O. Replacing those files with the older branch would risk discarding later fixes.

## Hardware target

Primary validation target:

- AMD Radeon RX 6600 XT (8 GiB VRAM)
- Intel Core i5-12400F
- 16 GiB system RAM
- Windows 11
- 1920x1080 output
- Game files may remain on HDD; place `LARP_CACHE_DIR` on an SSD when available.

The repository's published in-game validation is on an RX 7900 XTX, not an RX 6600 XT. This branch is therefore a configuration and validation target, not a claim that RX 6600 XT compatibility has been proven.

## Existing implementation in the predictive-streaming base

The base branch documents and implements these controls:

- HDD Auto/Soft/Full scheduling modes.
- Request priority for core world, roads, navmesh and collision data.
- Bounded RAM read-ahead (16 x 256 KiB defaults in Soft mode).
- HDD read chunk preemption.
- Optional Windows unbuffered I/O (`FILE_FLAG_NO_BUFFERING`) with 4 KiB alignment and buffered fallback.
- Optional persistent raw-cache entries for exact small HDD reads (up to 256 KiB).
- A persistent decoded DirectStorage result store with a configurable capacity (20 GiB default).
- Launcher and portable-script settings for cache location, worker count, I/O mode, read-ahead and priority.
- Camera-velocity-aware scheduling of requests already submitted by the game.

These features do not mean every game asset is prefetched, every HDD read is cached, or a particular throughput (such as 100 MB/s) is guaranteed.

## Important gaps — do not mark complete until implemented and tested

1. **World-asset prediction:** the current camera-velocity feature reorders submitted requests. It does not derive future building/road/vegetation archive offsets from world coordinates and does not synthesize safe future reads. Implementing that requires a verified mapping from world cells to archive/file ranges; guessing offsets can corrupt output or crash the game.
2. **True LRU eviction:** the persistent store is bounded and validates records, but its documented behavior is to stop accepting new entries at capacity. Add crash-safe eviction, index compaction and concurrent-reader protection before calling it LRU.
3. **Cache placement validation:** the launcher lets the user select a cache directory. Confirm that the chosen directory is on SSD and has sufficient free space; do not silently move game data.
4. **RX 6600 XT stability:** validate shader compilation, device-removed handling, VRAM pressure and sustained world streaming on the actual card and driver.
5. **Cold/warm performance evidence:** record repeatable measurements before changing defaults. Throughput alone is insufficient; measure time-to-visible geometry, disk active time, frame pacing, queue depth, cache hit rate and crash-free duration.

## Conservative starting profile for 16 GiB RAM / 8 GiB VRAM

Use the launcher **Settings → Storage & Streaming**:

- HDD Streaming Mode: **Soft** (Auto is also appropriate when Windows detects the game drive correctly).
- Disk I/O Method: **Buffered** initially. Test Direct I/O only as a separate A/B experiment; it is opt-in and driver/device dependent.
- Decoded DirectStorage Cache: **8–12 GiB** if that much SSD space is available; the documented 20 GiB default is a cap, not a requirement.
- Raw HDD Read Cache: **On**.
- RAM Read-ahead: **On**, start with the default 16 slots × 256 KiB.
- HDD Preemption Chunk: **512 KiB**.
- World & Collision Priority: **On**.
- Camera Velocity Scheduling: **On**.
- Soft Background Traffic: retain conservative defaults initially (2 concurrent background jobs and 8 MiB per 50 ms window).

Use the Series S memory profile and 1920x1080 output for an 8 GiB GPU. Keep ray tracing and optional frame-generation features disabled while establishing a stable baseline. Change one variable at a time and keep a known-good profile.

These are starting values for controlled testing, not a proven optimal preset for every title or HDD.

## Required test matrix before a release

| Test | Cold cache | Warm cache | Record |
|---|---:|---:|---|
| Initial world load | Yes | Yes | Time until buildings/roads/vegetation are visible |
| Fast travel / rapid camera movement | Yes | Yes | Missing geometry, pop-in, frame-time spikes |
| Collision and road streaming | Yes | Yes | Collision misses, late road geometry |
| Raw cache | Yes | Yes | Hit/miss counts, CRC failures, HDD active time |
| Direct I/O vs buffered | Yes | Yes | Errors, fallback count, throughput, stability |
| Cache at capacity | — | Yes | Eviction correctness, index integrity, disk use |
| Memory pressure | — | Yes | RAM/VRAM use, pool starvation, device removal |
| Long session | — | Yes | At least 30 minutes, crashes and memory growth |

Do not publish benchmark claims until the same scene, route, driver, resolution and cache state have been repeated and the raw measurements are attached.

## Release gate

A release candidate is not complete until all of the following are true:

- Windows x64 engine build succeeds from a clean checkout.
- Launcher build succeeds and its storage settings persist across restart.
- Packaged `vodka.exe` and `vodka-launcher.exe` are from the same build ID.
- SHA-256 manifest matches the produced archive.
- No game files, proprietary game assets or replacement game shaders are added to the repository.
- RX 6600 XT tests pass on the declared driver, including cold-cache world streaming and a sustained session.
- Any remaining limitations are stated in the release notes.

