# HDD streaming and cache tuning

This fork keeps the upstream DirectStorage implementation and its existing decoded-result cache. The options below are conservative launch-time controls for storage placement and cache sizing; they do not promise a particular MB/s rate.

## Recommended layout

- Keep the game files on the HDD if needed.
- Put `LARP_CACHE_DIR` on an SSD. The cache contains compiled and decoded data and benefits from fast random access.
- Keep `LARP_DATA_DIR` on a drive with enough free space for saves and settings.
- The decoded DirectStorage cache is controlled by `LARP_DSTORAGE_CACHE_GB`. This fork defaults to 20 GiB; set a smaller value when the SSD has less available space. HDD Soft mode defaults to two workers. Full mode asks for at least eight worker slots before the existing physical-RAM cap is applied (for example, the current cap is four workers on a 16 GiB PC); an explicit `LARP_DSTORAGE_WORKERS` overrides that policy.

## HDD streaming options

The graphical launcher exposes these controls in **Settings → Storage & Streaming** and saves them in `launcher-config.json`. They apply to the next Play launch. The portable `play.ps1` entry point reads the same saved launch settings.

- **HDD Streaming Mode:** Auto (default) selects Soft only when Windows positively detects a rotational HDD; Off disables the HDD-specific scheduler; Soft enables conservative priority-aware scheduling; Full enables broader read-ahead and the RAM-aware fast-worker split. Manually forcing Soft/Full on SSD is possible but is intended for testing.
- **DirectStorage Workers:** Auto means 2 workers in Soft mode and the runtime's installed-RAM-aware policy in Full mode. A manual value from 1–64 overrides the policy.
- **Disk I/O Method:** Buffered is the default and matches Hydra's default. Direct explicitly attempts Windows `FILE_FLAG_NO_BUFFERING` with per-worker overlapped handles. Reads are aligned to 4 KiB sectors; the runtime falls back to buffered reads per file if the drive or driver rejects the unbuffered request. Direct reads are capped to 1 MiB per turn.
- **Decoded DirectStorage Cache:** 20 GiB by default, stored in the launcher Cache Directory. This cache holds decoded BCPack/ZLIB and eligible raw-read results; it is not a full copy of the game. Set 0 to disable the cache. The Cache Directory should be on an SSD.
- **Raw HDD Read Cache:** Allows exact small, file-backed, uncompressed HDD reads (up to 256 KiB) to use the persistent SSD store. The first miss still reads from HDD; later exact requests can be served from SSD. Cache keys include file identity, offset and sizes, and records are CRC-checked.
- **RAM Read-ahead:** On by default. Soft applies the 16-slot × 256 KiB window to small reads from `.ttpf` and `levels.rpf`; Full applies it to all eligible HDD-backed files. Slots are configurable from 1–64 and block size from 64–1024 KiB. This is a bounded RAM window, allocated lazily when the first eligible HDD read occurs.
- **HDD Preemption Chunk:** 512 KiB by default, configurable from 64 KiB to 4 MiB. Each chunk releases the HDD arbiter so queued urgent work can preempt a long read. When Direct I/O is selected, individual chunks are capped at 1 MiB to stay within the Direct I/O scratch-buffer limit.
- **World & Collision Priority:** On by default. Promotes core world archives, roads, navmesh and collision requests independently of camera movement.
- **Camera Velocity Scheduling:** On by default for Soft/Full. Uses the render-thread camera velocity estimate to demote background requests while moving quickly or when the queue backs up. It only reorders DirectStorage requests already submitted by the game; it does not invent future asset reads.
- **Soft Background Traffic:** Soft mode defaults to at most 2 concurrent non-urgent jobs, with a separate single-job cap for background-media class 0, and an 8 MiB budget per 50 ms window for normal assets and background media independently. Concurrency is configurable from 1–8; the byte budget is configurable from 1–128 MiB. These limits do not throttle urgent world/collision jobs.

Raw-read and decoded caches share the bounded persistent store. The cache writer is background and bounded; a cache miss remains on the normal read path.

## Example PowerShell launch

```powershell
$env:LARP_CACHE_DIR = 'D:\VODKA-Cache'
$env:LARP_DSTORAGE_CACHE_GB = '20'
$env:LARP_DSTORAGE_IO = 'buffered' # default; set to 'direct' only for testing
$env:LARP_DSTORAGE_RAW_CACHE = '1'
.\play.ps1 -Game 'E:\Games\MyGame'
```

Replace the paths with your actual SSD and game folders. When using `vodka-launcher.exe`, the HDD options above are set automatically for a detected rotational game drive; the explicit settings are useful when launching with `play.ps1` or overriding the defaults.

## Important limitations

- The DirectStorage scheduler already has weighted request priorities, staging-buffer backpressure, bounded head-of-line bypass, and independent file handles per worker. Do not add a second competing scheduler around it.
- On HDD-backed game drives, Soft uses a conservative two-worker default to limit competing random reads. Full leaves the worker count unset so the runtime can apply its RAM-aware policy; set `LARP_DSTORAGE_WORKERS` to override it. On SSD or unknown media, the upstream worker policy remains in place.
- The persistent store caches decoded BCPack file requests; it is not a transparent full copy of the game and does not imply every HDD read is served from SSD.
- Direct I/O is opt-in and has a buffered fallback; raw-cache entries are limited to exact small raw reads and CRC-checked. These paths still need cold/warm in-game validation on each drive and driver.
- Moving the cache to SSD can improve cache hits and shader/pipeline access, but first-time uncached reads still come from the HDD.
- Verify improvements with repeatable cold-cache and warm-cache tests. Record HDD active time, read throughput, frame pacing, and time until world geometry appears.


## Camera-velocity-aware streaming scheduling

When LARP_DSTORAGE_PRIO_HDD is soft or full, camera-velocity scheduling is enabled by default. Set LARP_CAMERA_VELOCITY_PREFETCH=0 to disable it, or =1 to request it explicitly.

The render thread samples the title's world-space camera position and estimates smoothed camera speed. Submitted DirectStorage reads are classified by source file: core world, roads, navmesh and collision data receive urgent priority; ordinary assets remain normal; audio, movies, animation and speech are treated as background. Background reads are demoted while camera speed reaches 10 m/s, the forward lookahead estimate reaches 4 m, or the pending queue exceeds 64 requests.

This is scheduling of requests the game has already submitted. It does not fabricate asset requests or know the exact future files for a location; the game still decides which assets to stream. The feature preserves the existing decoded cache, raw SSD cache, read-ahead and Direct I/O paths.
