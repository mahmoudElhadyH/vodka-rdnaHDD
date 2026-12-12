# HDD streaming and cache tuning

This fork keeps the upstream DirectStorage implementation and its existing decoded-result cache. The options below are conservative launch-time controls for storage placement and cache sizing; they do not promise a particular MB/s rate.

## Recommended layout

- Keep the game files on the HDD if needed.
- Put `LARP_CACHE_DIR` on an SSD. The cache contains compiled and decoded data and benefits from fast random access.
- Keep `LARP_DATA_DIR` on a drive with enough free space for saves and settings.
- The decoded DirectStorage cache is controlled by `LARP_DSTORAGE_CACHE_GB`. This fork defaults to 20 GiB; set a smaller value when the SSD has less available space. HDD Soft mode defaults to two workers. Full mode asks for at least eight worker slots before the existing physical-RAM cap is applied (for example, the current cap is four workers on a 16 GiB PC); an explicit `LARP_DSTORAGE_WORKERS` overrides that policy.

## HDD streaming options

The launcher detects a rotational HDD for the game volume and enables these options for Play unless an explicit environment override is present:

- `LARP_DSTORAGE_PRIO_HDD=soft` (default): 512 KiB maximum HDD read chunks, priority-aware C-LOOK arbitration, and a 16-slot × 256 KiB RAM read-ahead window for small reads from `.ttpf` and `levels.rpf`. Soft workers run at below-normal thread priority.
- `LARP_DSTORAGE_PRIO_HDD=full` (or `1`): enables the same chunked HDD arbitration plus 16-slot × 256 KiB RAM read-ahead for small reads from every HDD-backed file, not only `.ttpf` / `levels.rpf`. Full workers run at normal thread priority, request at least eight workers before the installed-RAM cap, and enable the raw SSD cache by default. The first two workers can service HDD misses; additional workers are reserved for memory, SSD, and indexed persistent-cache candidates. Cache-index presence is only a hint: the actual record is verified and an invalid entry can fall through to HDD. On a 16 GiB PC, VODKA's existing RAM cap still limits the automatic worker count to four.
- Buffered I/O is the default on HDD, matching Hydra's conservative default. `LARP_DSTORAGE_IO=direct` explicitly attempts Windows unbuffered Direct I/O using per-worker overlapped handles. Reads are aligned to 4 KiB sectors; the runtime falls back to buffered reads per file if the drive or driver rejects the unbuffered request. Use `LARP_DSTORAGE_IO=buffered` to force the default path.
- `LARP_DSTORAGE_RAW_CACHE=1`: allow small, file-backed, uncompressed HDD reads (up to 256 KiB) to use the existing persistent SSD store. Cache keys include the file identity, offset, sizes and transform bits; records are CRC-checked. The first miss still reads from HDD and is queued for background storage; later exact requests can be served from the SSD cache. Set this to `0` to disable raw caching.
- Soft mode now applies Hydra-style admission control before starting non-urgent jobs: at most 2 concurrent non-urgent reads, a separate single-job cap for background-media class 0, and an 8 MiB budget per 50 ms window for normal assets and for background media independently. These can be tuned with `LARP_DSTORAGE_SOFT_BG_CONC` (1–8, default 2) and `LARP_DSTORAGE_SOFT_MB_PER_FRAME` (1–128 MiB, default 8). Urgent world/collision jobs are not throttled by these limits.

The decoded BCPack cache and raw-read cache share the same store and its 20 GiB default cap. This is a maximum, not a preallocated file. The writer is background and bounded; cache misses remain on the normal read path.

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
