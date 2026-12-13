# Hydra HDD streaming port (work in progress)

This branch ports the storage-side part of Victory-Hydra into VODKA's existing
DirectStorage implementation. It does not replace VODKA's scheduler, decoded
BCPack store, mip landing, or destination tracking.

## Current implementation

- Detects the physical backing volume once per DirectStorage file open using
  Windows' storage seek-penalty descriptor. This follows virtual drive mappings
  because detection starts from the opened handle's final host path.
- Uses a C-LOOK arbiter for HDD reads: higher-priority archive classes are
  served first; equal-priority reads prefer the forward sweep on the active file.
- Splits large HDD reads into at most 512 KiB lock windows so urgent reads can
  be scheduled between chunks.
- Uses a lazy 16-slot x 256 KiB read-ahead cache (4 MiB maximum), aligned to
  4 KiB, with LRU replacement. Individual requests up to 128 KiB can hit it.
- Assigns conservative path-based bands: world/collision/roads/navmesh urgent,
  ordinary assets normal, audio/video/animation background.
- Leaves the existing non-HDD read path unchanged.

## Configuration

- Unset or `LARP_DSTORAGE_HDD=auto`: detect HDD automatically (default).
- `LARP_DSTORAGE_HDD=1`: force the HDD scheduler for testing.
- `LARP_DSTORAGE_HDD=0`: disable the HDD path.

Do not force the HDD path on an SSD for normal play; the C-LOOK serialization is
designed to reduce seek thrashing on spinning disks.

## Not yet ported

This is not the complete Hydra system. The following remain separate work:
camera-velocity telemetry and its bridge into DirectStorage, raw SSD stream
cache, HDD soft background concurrency/bytes-per-frame throttling, physical
page wakeup, and any title-specific streaming hooks. The existing VODKA mip
and pager code must remain authoritative; Hydra's build-specific executable
hooks cannot be copied without verifying the target executable's hash and
instruction bytes.

## Validation status

The branch is under GitHub Actions Clippy validation. Do not merge or ship a
release until Windows x64 Clippy and runtime tests pass, and then test on both
an HDD-backed game directory with SSD cache and a native SSD install.
