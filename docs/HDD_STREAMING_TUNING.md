# HDD streaming and cache tuning

This fork keeps the upstream DirectStorage implementation and its existing decoded-result cache. The options below are conservative launch-time controls for storage placement and cache sizing; they do not promise a particular MB/s rate.

## Recommended layout

- Keep the game files on the HDD if needed.
- Put `LARP_CACHE_DIR` on an SSD. The cache contains compiled and decoded data and benefits from fast random access.
- Keep `LARP_DATA_DIR` on a drive with enough free space for saves and settings.
- The existing decoded DirectStorage cache is controlled by `LARP_DSTORAGE_CACHE_GB`. Its current upstream default is 256 GB; set a smaller value when the SSD has less available space.

## Example PowerShell launch

```powershell
$env:LARP_CACHE_DIR = 'D:\\VODKA-Cache'
$env:LARP_DSTORAGE_CACHE_GB = '20'
.\\play.ps1 -Game 'E:\\Games\\MyGame'
```

Replace the paths with your actual SSD and game folders. The cache cap is a maximum, not a preallocated file; actual use grows as eligible decoded requests are cached.

## Important limitations

- The DirectStorage scheduler already has weighted request priorities, staging-buffer backpressure, and bounded head-of-line bypass. Do not add a second competing scheduler around it.
- The persistent store caches decoded BCPack file requests; it is not a transparent full copy of the game and does not imply every HDD read is served from SSD.
- No Direct I/O / raw-cache path is enabled by this document. Such a path needs alignment, fallback, and correctness tests against the title's actual I/O patterns before being enabled.
- Moving the cache to SSD can improve cache hits and shader/pipeline access, but first-time uncached reads still come from the HDD.
- Verify improvements with repeatable cold-cache and warm-cache tests. Record HDD active time, read throughput, frame pacing, and time until world geometry appears.
