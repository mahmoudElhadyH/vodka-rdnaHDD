# Hydra HDD streaming port (work in progress)

This branch ports the storage-side part of Victory-Hydra into VODKA's existing
DirectStorage implementation. It does not replace VODKA's scheduler, decoded
BCPack store, mip landing, or destination tracking.

## Current implementation

- Detects the physical backing volume once per DirectStorage file open using
  Windows' storage seek-penalty descriptor. SSD game installs retain the stock
  path; the launcher defaults to `LARP_DSTORAGE_HDD=full`, which auto-detects
  HDDs rather than forcing HDD scheduling on SSDs.
- Uses a C-LOOK arbiter for HDD reads: urgent world/collision/road/navmesh reads
  preempt normal assets and background media; equal-priority reads prefer the
  forward sweep on the active file.
- Splits large HDD reads into at most 512 KiB lock windows so urgent reads can
  be scheduled between chunks.
- Uses a lazy 16-slot x 256 KiB read-ahead cache (4 MiB maximum), aligned to
  4 KiB, with LRU replacement. Individual requests up to 128 KiB can hit it.
- Gives world maps, building models, roads, collision, navmesh and script
  archives urgent service ahead of normal textures and background media.
- After three contiguous reads from the same file, camera-speed read-ahead may
  fetch one following aligned block into the bounded RAM cache. It requires at
  least 8 m/s, green stream-pool headroom and no waiting urgent world request;
  cache misses and speculative I/O failures never delay or fail the real read.
- Adds periodic diagnostics-build HDD telemetry for requested bytes, RAM read-ahead hits,
  predictive bytes, camera speed and stream-pool headroom.
- Opens a second per-worker handle with `FILE_FLAG_NO_BUFFERING` and
  `FILE_FLAG_OVERLAPPED` in full mode. Reads use sector-aligned 4 KiB scratch
  buffers and fall back to buffered I/O per file if direct open/read fails.
- Extends the existing persistent VODKA store to cache small raw file-backed
  reads (up to 256 KiB) when the game's source is on an HDD and the configured
  cache directory is confirmed to be on an SSD. The existing decoded BCPack
  cache remains in place; raw cache misses do not wait for the background writer.
  Predictively fetched aligned source blocks are also written to that same SSD
  store and can satisfy later reads by file version, offset and block length.
  The shared store defaults to 8 GiB and preserves at least 5 GiB of free space
  on the cache volume (a lower effective cap is used when space is tight).
- Connects the hash-verified camera-motion global, stream-pool used/budget and
  pressure counters, and `g_TexStreamDist`. At camera speeds of 8 m/s or more,
  it smoothly expands the game's own texture streaming distance up to 55 m only
  while the stream pool has green headroom; yellow/red pressure restores stock.
- In `soft` and `full` modes, normal/background HDD traffic is limited to
  8 MiB per 50 ms for normal assets and 2 MiB per 50 ms for background media while camera speed is at least 8 m/s. Urgent world
  reads bypass the throttle.
- Retains VODKA's existing weighted queue scheduler, staging budget, bounded
  head-of-line bypass, RAM-aware worker count, thread priority, mip landing,
  pager and texture upload queue rather than replacing them with incompatible
  Hydra copies.

## Configuration

- Unset or `LARP_DSTORAGE_HDD=auto`: detect HDD automatically, without the
  optional full-mode features.
- `LARP_DSTORAGE_HDD=soft`: auto-detect HDDs and enable camera-aware background
  throttling.
- `LARP_DSTORAGE_HDD=full`: auto-detect HDDs and enable direct I/O, raw SSD
  cache (only when the cache directory is on an SSD), and stream-distance bias.
- `LARP_DSTORAGE_HDD=1`: force the HDD scheduler for testing; this does not
  force direct I/O or raw cache.
- `LARP_DSTORAGE_HDD=0`: disable the HDD path.
- `LARP_DSTORAGE_DIRECT_IO=0`: disable direct I/O while keeping other full-mode
  features.
- `LARP_CAMERA_VELOCITY_PREFETCH=0` (or `LARP_STREAM_PREFETCH=0`): disable
  camera-speed texture-distance expansion and predictive sequential read-ahead.
- `LARP_DSTORAGE_RAW_CACHE=0`: disable raw SSD caching; `=1` enables it when the
  HDD path is active and the cache directory is confirmed on an SSD.
- `LARP_DSTORAGE_CACHE_GB`: override the 8 GiB shared decoded/raw cache cap; the
  5 GiB free-space reserve still applies.

Do not force the HDD path on an SSD for normal play; the C-LOOK serialization is
designed to reduce seek thrashing on spinning disks. Raw caching is skipped
unless the configured cache directory is confirmed to be on an SSD.

## Remaining compatibility work

- Hydra's physical-page texture wakeup and title-specific page hooks are not
  copied. The target build currently rejects DirectStorage physical-page
  destinations; enabling them requires matching the exact title ABI and proving
  the wakeup path cannot expose stale or unmapped GPU pages.
- The persistent VODKA store is append-only and stops accepting new entries at
  its cap; Hydra's ring-cache eviction/free-space policy is not yet ported.
- The camera bridge uses verified title globals to expand the game's own
  stream-distance threshold and gate sequential file read-ahead. It does not
  invent archive offsets or claim a world-coordinate-to-file mapping.
- VODKA's existing mip/pager/staging implementations are retained. Their
  internal contracts differ from Hydra's similarly named modules, so they are
  not replaced by blind file copies.

## Validation status

The branch is under GitHub Actions Clippy validation. Do not merge or ship a
release until Windows x64 Clippy and runtime tests pass, and then test on both
an HDD-backed game directory with SSD cache and a native SSD install.
