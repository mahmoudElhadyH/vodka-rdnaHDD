<#
.SYNOPSIS
Starts the game with vodka-rdna on an AMD Radeon card.
.DESCRIPTION
Run it from the folder vodka.exe is in (the extracted release). On the first start it
downloads VODKA's replacement shaders (from VODKA's own v0.6.1 release), Microsoft's Direct3D 12
runtime and AMD FidelityFX with get-runtimes.ps1, which checks each file against a pinned SHA-256.
Then it starts the game.
.PARAMETER Game
Your copy of the game: its folder, or game_scarlett_master.exe in it. Asked for once and
remembered in play.txt beside vodka.exe.
.PARAMETER Console
series-x (default) or series-s. Series S needs less card memory.
.PARAMETER Resolution
The output size, such as 1920x1080 or 2560x1440. Default: the game's own (4K on Series X).
.PARAMETER FrameRate
The frame rate cap. Default 60 (the game's own is 30).
.NOTES
Saves, settings and caches are the launcher's (vodka-launcher.exe): %APPDATA%\app.vglalala.vodka-rdna\data
and \cache, or the folders its launcher-config.json names. LARP_DATA_DIR and LARP_CACHE_DIR override them.
.EXAMPLE
.\play.ps1 -Game 'D:\Games\MyGame'
#>
[CmdletBinding()]
param(
    [string]$Game,
    [ValidateSet('series-x', 'series-s')] [string]$Console = 'series-x',
    [string]$Resolution,
    [ValidateRange(20, 240)] [int]$FrameRate = 60
)
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$exe = Join-Path $here 'vodka.exe'
if (-not (Test-Path -LiteralPath $exe)) { throw "vodka.exe is not beside this script ($here)." }

$note = Join-Path $here 'play.txt'
if (-not $Game -and (Test-Path -LiteralPath $note)) { $Game = (Get-Content -LiteralPath $note -TotalCount 1).Trim() }
if (-not $Game) { $Game = (Read-Host 'The folder of your copy of the game').Trim('"', ' ') }
if (Test-Path -LiteralPath $Game -PathType Container) { $Game = Join-Path $Game 'game_scarlett_master.exe' }
if (-not (Test-Path -LiteralPath $Game -PathType Leaf)) { throw "No game at '$Game'. Give the folder that holds game_scarlett_master.exe." }
Set-Content -LiteralPath $note -Value $Game -Encoding utf8

$need = @()
$pack = Join-Path $here 'scripts\shader-pack.sha256'
if (Test-Path -LiteralPath $pack) {
    foreach ($line in Get-Content -LiteralPath $pack) {
        $name = ($line.Trim() -split '\s+', 2)[1]
        if ($name -and -not (Test-Path -LiteralPath (Join-Path $here "shader-replace\$name"))) { $need += 'Shaders'; break }
    }
}
if (-not (Test-Path -LiteralPath (Join-Path $here 'D3D12\D3D12Core.dll'))) { $need += 'D3D12' }
if (-not (Test-Path -LiteralPath (Join-Path $here 'fsr\amd_fidelityfx_loader_dx12.dll'))) { $need += 'FSR' }
if ($need) {
    Write-Host "Downloading $($need -join ', ') from their publishers..."
    & (Join-Path $here 'scripts\get-runtimes.ps1') -Destination $here -Components $need
}

# The launcher's folders, so the two share saves and the compiled caches: its config beside
# vodka.exe (a portable install) or in its own AppData folder; without one, its defaults.
$base = if (Test-Path -LiteralPath 'F:\UserData' -PathType Container) { 'F:\UserData\vodka-rdna-launcher' } else { Join-Path $env:APPDATA 'app.vglalala.vodka-rdna' }
$paths = $null
$launchSettings = $null
foreach ($cfg in @((Join-Path $here 'launcher-config.json'), (Join-Path $base 'launcher-config.json'))) {
    if (Test-Path -LiteralPath $cfg -PathType Leaf) {
        $base = Split-Path -LiteralPath $cfg
        try {
            $launcherConfig = Get-Content -LiteralPath $cfg -Raw -Encoding UTF8 | ConvertFrom-Json
            $paths = $launcherConfig.paths
            $launchSettings = $launcherConfig.launch
        } catch { }
        break
    }
}
$gameData = Join-Path (Split-Path -LiteralPath $Game) 'data'
$dataDir = if ($paths -and $paths.dataDir) { $paths.dataDir } elseif (Test-Path -LiteralPath $gameData -PathType Container) { $gameData } else { Join-Path $base 'data' }
$cacheDir = if ($paths -and $paths.cacheDir) { $paths.cacheDir } else { Join-Path $base 'cache' }

# Set for this run only: a window that runs the script again starts clean.
$names = 'LARP_FSR_PATH', 'LARP_RESOLUTION', 'LARP_FRAME_RATE', 'LARP_DATA_DIR', 'LARP_CACHE_DIR', 'LARP_DSTORAGE_CACHE_GB', 'LARP_DSTORAGE_WORKERS', 'LARP_DSTORAGE_PRIO_HDD', 'LARP_DSTORAGE_IO', 'LARP_DSTORAGE_RAW_CACHE', 'LARP_DSTORAGE_READAHEAD', 'LARP_DSTORAGE_READAHEAD_SLOTS', 'LARP_DSTORAGE_READAHEAD_KB', 'LARP_DSTORAGE_CHUNK_KB', 'LARP_DSTORAGE_WORLD_PRIORITY', 'LARP_DSTORAGE_SOFT_BG_CONC', 'LARP_DSTORAGE_SOFT_MB_PER_FRAME', 'LARP_CAMERA_VELOCITY_PREFETCH'
$saved = @{}
foreach ($k in $names) { $saved[$k] = [Environment]::GetEnvironmentVariable($k, 'Process') }
try {
    if (-not $env:LARP_FSR_PATH) { $env:LARP_FSR_PATH = Join-Path $here 'fsr' }
    if ($Resolution) { $env:LARP_RESOLUTION = $Resolution }
    if ($PSBoundParameters.ContainsKey('FrameRate') -or -not $env:LARP_FRAME_RATE) { $env:LARP_FRAME_RATE = "$FrameRate" }
    if (-not $env:LARP_DATA_DIR) { $env:LARP_DATA_DIR = $dataDir }
    if (-not $env:LARP_CACHE_DIR) { $env:LARP_CACHE_DIR = $cacheDir }

    # The portable PowerShell entry point uses the same saved Storage & Streaming
    # settings as vodka-launcher.exe. Clear storage overrides inherited from a shell
    # first so the launcher-config.json choices are authoritative.
    $storageEnv = $names | Where-Object { $_ -like 'LARP_DSTORAGE_*' -or $_ -eq 'LARP_CAMERA_VELOCITY_PREFETCH' }
    foreach ($key in $storageEnv) { [Environment]::SetEnvironmentVariable($key, $null, 'Process') }

    $drive = (Split-Path -Qualifier $Game).TrimEnd(':')
    $disk = $null
    if ($drive) {
        $disk = Get-Partition -DriveLetter $drive -ErrorAction SilentlyContinue |
            Get-Disk -ErrorAction SilentlyContinue |
            Select-Object -First 1
    }
    $mediaProperty = if ($disk) { $disk.PSObject.Properties['MediaType'] } else { $null }
    $media = if ($mediaProperty) { [string]$mediaProperty.Value } else { $null }

    $requestedMode = if ($launchSettings -and $launchSettings.dstorageHddMode) {
        [string]$launchSettings.dstorageHddMode
    } else { 'auto' }
    $hddMode = switch ($requestedMode.Trim().ToLowerInvariant()) {
        'off' { 'off'; break }
        'soft' { 'soft'; break }
        'full' { 'full'; break }
        default { if ($media -eq 'HDD') { 'soft' } else { 'off' } }
    }

    if ($launchSettings -and $launchSettings.dstorageCacheGb -ne $null) {
        $env:LARP_DSTORAGE_CACHE_GB = [string]$launchSettings.dstorageCacheGb
    } else {
        $env:LARP_DSTORAGE_CACHE_GB = '20'
    }

    if ($hddMode -ne 'off') {
        $env:LARP_DSTORAGE_PRIO_HDD = $hddMode
        $io = if ($launchSettings -and $launchSettings.dstorageIo) { [string]$launchSettings.dstorageIo } else { 'buffered' }
        $env:LARP_DSTORAGE_IO = $io
        $env:LARP_DSTORAGE_RAW_CACHE = if ($launchSettings -and $launchSettings.dstorageRawCache -eq $false) { '0' } else { '1' }
        $env:LARP_DSTORAGE_READAHEAD = if ($launchSettings -and $launchSettings.dstorageReadahead -eq $false) { '0' } else { '1' }
        $env:LARP_DSTORAGE_READAHEAD_SLOTS = if ($launchSettings -and $launchSettings.dstorageReadaheadSlots) { [string]$launchSettings.dstorageReadaheadSlots } else { '16' }
        $env:LARP_DSTORAGE_READAHEAD_KB = if ($launchSettings -and $launchSettings.dstorageReadaheadKb) { [string]$launchSettings.dstorageReadaheadKb } else { '256' }
        $env:LARP_DSTORAGE_CHUNK_KB = if ($launchSettings -and $launchSettings.dstorageChunkKb) { [string]$launchSettings.dstorageChunkKb } else { '512' }
        $env:LARP_DSTORAGE_WORLD_PRIORITY = if ($launchSettings -and $launchSettings.dstorageWorldPriority -eq $false) { '0' } else { '1' }
        $env:LARP_CAMERA_VELOCITY_PREFETCH = if ($launchSettings -and $launchSettings.dstorageCameraPrefetch -eq $false) { '0' } else { '1' }

        if ($launchSettings -and $launchSettings.dstorageWorkers -ne $null) {
            $env:LARP_DSTORAGE_WORKERS = [string]$launchSettings.dstorageWorkers
        } elseif ($hddMode -eq 'soft') {
            $env:LARP_DSTORAGE_WORKERS = '2'
        }
        if ($hddMode -eq 'soft') {
            $env:LARP_DSTORAGE_SOFT_BG_CONC = if ($launchSettings -and $launchSettings.dstorageSoftBgConc) { [string]$launchSettings.dstorageSoftBgConc } else { '2' }
            $env:LARP_DSTORAGE_SOFT_MB_PER_FRAME = if ($launchSettings -and $launchSettings.dstorageSoftMbPerFrame) { [string]$launchSettings.dstorageSoftMbPerFrame } else { '8' }
        }
    }

    Write-Host "Storage profile: $hddMode · I/O: $(if ($hddMode -eq 'off') { 'not used' } else { $env:LARP_DSTORAGE_IO }) · workers: $(if ($env:LARP_DSTORAGE_WORKERS) { $env:LARP_DSTORAGE_WORKERS } else { 'Auto' })"

    New-Item -ItemType Directory -Force -Path $env:LARP_DATA_DIR, $env:LARP_CACHE_DIR | Out-Null
    Write-Host "Saves and settings: $env:LARP_DATA_DIR"
    Write-Host 'Starting. The first start compiles shaders and pipelines: 10 to 25 minutes at the start screen.'
    Write-Host 'If the game closes during that first start, run this again: what was compiled is kept.'
    & $exe run $Game --execute --console $Console
    $code = $LASTEXITCODE
} finally {
    foreach ($k in $names) { [Environment]::SetEnvironmentVariable($k, $saved[$k], 'Process') }
}
exit $code
