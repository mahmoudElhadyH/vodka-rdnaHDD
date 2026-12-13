Warning: truncated output (original token count: 46393)
Total output lines: 4754

import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { getCurrentWebview } from '@tauri-apps/api/webview'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { open } from '@tauri-apps/plugin-dialog'
import {
  advancedEngineFields,
  advancedGroup,
  advancedGroups,
  advancedOverrideFields,
  autoCenterOptions,
  friendlyDescriptions,
  gameTabLaunchFields,
  dualsenseFields,
  gameTabPathKeys,
  graphicsTabFields,
  icons,
  isBinarySwitchDef,
  keybindGroups,
  launchFields,
  pathFields,
  postfxFields,
  worldFields,
  promptStyleOptions,
  runtimeHighlights,
  segmentedTitleControls,
  settingsTabs,
  sprintModeOptions,
  upscalingTabFields,
  type LaunchFieldMeta,
  type SegmentedOption,
} from './controls'
import { LAUNCHER_LANGUAGES, setLanguage, t } from './i18n'
import {
  applyThemeToDocument,
  buildThemeForPreset,
  contrastInkForHex,
  CORE_TOKEN_KEYS,
  detectActivePreset,
  formatCssTokensSnippet,
  getPreset,
  hasCustomTokenOverrides,
  isValidHex,
  normalizeHex,
  PALETTE_PRESETS,
  resolveEffectiveTokens,
  THEME_TOKENS,
} from './palette'
import type {
  AutoCenterMode,
  Bindings,
  BindingsPayload,
  Bootstrap,
  Config,
  Definition,
  Hardware,
  Language,
  LaunchOptions,
  LiveTelemetry,
  LogFilter,
  LogLine,
  Package,
  PathCheckState,
  Paths,
  PresetId,
  ProcessKind,
  ProcessStatus,
  PromptStyle,
  RuntimeProgress,
  SaveSource,
  SetupCheck,
  SettingsTab,
  ShaderStats,
  SprintMode,
  StoredLogLine,
  Tab,
  UpdateInfo,
  UpdateProgress,
  Values,
} from './types'
import './theme.css'
import './style.css'
import './shell.css'

const TABS: { id: Tab; label: string; icon: string }[] = [
  { id: 'Play', label: 'Play', icon: icons.play },
  { id: 'Setup', label: 'PC Setup', icon: icons.setup },
  { id: 'Settings', label: 'Settings', icon: icons.settings },
  { id: 'Runtimes', label: 'Runtimes', icon: icons.runtimes },
  { id: 'Console', label: 'Console', icon: icons.console },
]

const TITLE_CASE: Values = {
  default: 'Auto',
  borderless: 'Borderless',
  windowed: 'Windowed',
  dlss: 'DLSS',
  fsr: 'FSR',
  xess: 'XeSS',
  rcas: 'RCAS',
  cas: 'CAS',
  off: 'Off',
  on: 'On',
  boost: 'Boost',
  hardware: 'Hardware',
  native: 'Native / DLAA (Experimental)',
  quality: 'Quality',
  balanced: 'Balanced',
  performance: 'Perf',
  'ultra quality': 'Ultra Quality',
  'ultra performance': 'Ultra Perf',
  '2x': '2×',
  '3x': '3×',
  '4x': '4×',
  low: 'Low',
  medium: 'Medium',
  high: 'High',
  ultra: 'Ultra',
  full: 'Full',
}

const MAX_LOG_LINES = 8000
const app = document.querySelector<HTMLDivElement>('#app')!

/* Application State */
let boot: Bootstrap
let config: Config
let tab: Tab = 'Play'
let hardware: Hardware | undefined
let values: Values = {}
let definitions = new Map<string, Definition>()
let process: ProcessStatus | undefined
let starting = false
let stopping = false
let runtimeBusy = false
let runtimeLoading = false
let runtimeProgress: RuntimeProgress | undefined
let updateInfo: UpdateInfo | undefined
let updateChecking = false
let updateInstalling = false
let updateProgress: UpdateProgress | undefined
let updateDismissed = false
let packages: Package[] = []
let runtimesChecked = false
let runtimeRequest = 0
let settingsRequest = 0
let configQueue: Promise<void> = Promise.resolve()
let settingsQueue: Promise<void> = Promise.resolve()
let pendingSettingWrites: Values = {}
let settingFlushTimer: number | undefined
let savingCount = 0
let saveFlashText = ''
let saveFlashTimer: number | undefined
let ready = false
let pathStates: Record<keyof Paths, PathCheckState> = {
  gameDir: { state: 'missing', detail: 'Checking…' },
  larpExe: { state: 'missing', detail: 'Checking…' },
  dataDir: { state: 'missing', detail: 'Checking…' },
  cacheDir: { state: 'missing', detail: 'Checking…' },
  bindings: { state: 'optional', detail: 'Optional' },
  shaderReplace: { state: 'optional', detail: 'Auto' },
}
type NoticeAction = { label: string; action: string; primary?: boolean }
let notice: { text: string; error: boolean; actions?: NoticeAction[] } | undefined
let logLines: StoredLogLine[] = []
let logFilter: LogFilter = 'all'
let autoScroll = true
let search = ''
let settingsTab: SettingsTab = 'graphics'
let untestedOpen = false
let paletteOpen = false
let tokensOpen = false
let colorSaveTimer: number | undefined
let copyFeedbackTimer: number | undefined
let bindingsState: Bindings | undefined
let bindingsPath = ''
let bindingsExists = false
let bindingsLoading = false
let bindingsError: string | undefined
let bindingsSaveTimer: number | undefined
let capturingBind: { action: string; index: number | null } | null = null
let lookKeysOpen = false

let telemetry: LiveTelemetry = { startedAt: null, fps: null, frameMs: null }
let shaderStats: ShaderStats = { translated: null, total: null, cached: null, pipelines: null }
let shaderPipelineSum = 0

/* ============================================================================
 * Utilities
 * ============================================================================ */

function el<T extends HTMLElement = HTMLElement>(id: string): T | null {
  return document.getElementById(id) as T | null
}

function esc(value: unknown): string {
  return String(value ?? '').replace(/[&<>"']/g, ch => ({
    '&': '&amp;',
    '<': '&lt;',
    '>': '&gt;',
    '"': '&quot;',
    "'": '&#39;',
  })[ch]!)
}

function displayToken(value: string): string {
  return TITLE_CASE[value] ?? value
}

function baseName(path: string): string {
  const clean = path.replace(/[\\/]+$/, '')
  return clean.split(/[\\/]/).pop() || clean
}

function formatBytes(bytes: number): string {
  if (bytes >= 1024 ** 3) return (bytes / 1024 ** 3).toFixed(1).replace(/\.0$/, '') + ' GiB'
  if (bytes >= 1024 ** 2) return (bytes / 1024 ** 2).toFixed(1).replace(/\.0$/, '') + ' MiB'
  if (bytes >= 1024) return Math.round(bytes / 1024) + ' KiB'
  return bytes + ' B'
}

function formatDuration(ms: number): string {
  const totalSec = Math.max(0, Math.floor(ms / 1000))
  const hours = Math.floor(totalSec / 3600)
  const mins = Math.floor((totalSec % 3600) / 60)
  const secs = totalSec % 60
  const pad = (n: number) => String(n).padStart(2, '0')
  return hours > 0 ? `${pad(hours)}:${pad(mins)}:${pad(secs)}` : `${pad(mins)}:${pad(secs)}`
}

function formatTimestamp(): string {
  const d = new Date()
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`
}

function compactGpuName(gpu: string | null | undefined): string {
  if (!gpu) return hardware ? 'No GPU reported' : 'Detecting…'
  return gpu
    .replace(/\bNVIDIA\s+GeForce\s+/i, '')
    .replace(/\bAMD\s+Radeon\s+/i, 'Radeon ')
    .replace(/\bIntel\(R\)\s+/i, 'Intel ')
    .replace(/\(TM\)|\(R\)/g, '')
    .replace(/\s+/g, ' ')
    .trim()
}

/** What "Install All Missing" fetches (runtimes.rs install(): keep the two in step). DLSS, Streamline,
 *  MFG-Unlocker and XeSS are optional single installs on vodka-rdna. */
const CORE_RUNTIME_IDS = new Set(['shaders', 'agility', 'sdl', 'fsr'])
function coreRuntimes(): Package[] {
  return packages.filter(p => CORE_RUNTIME_IDS.has(p.id))
}

function isNvidiaGpu(): boolean {
  // vodka-rdna: a card that could not be read counts as AMD's.
  return Boolean(hardware?.gpu && /nvidia|geforce|rtx|gtx/i.test(hardware.gpu))
}

function isIntelGpu(): boolean {
  return Boolean(hardware?.gpu && /\bintel\b|\barc\b/i.test(hardware.gpu))
}

function frameGenerationOptions(): SegmentedOption[] {
  const gen = settingValue('frame_generator')
  const xessNonIntel = gen === 'xess' && !isIntelGpu()
  const fsrOnly2x = gen === 'fsr'
  if (!xessNonIntel && !fsrOnly2x) return segmentedTitleControls.frame_generation
  const reason = fsrOnly2x
    ? 'FSR Frame Generation supports 2× only.'
    : 'Intel XeSS Frame Generation runs at 2× on NVIDIA/AMD GPUs (3×/4× require Intel Arc).'
  return segmentedTitleControls.frame_generation.map(opt =>
    opt.value === '3x' || opt.value === '4x' ? { ...opt, disabled: true, title: reason } : opt,
  )
}

function larpRootDir(): string {
  return config.paths.larpExe.replace(/[\\/][^\\/]+$/, '')
}

function isBusyProcess(): boolean {
  return starting || !!process?.active
}

function settingValue(key: string): string {
  return pendingSettingWrites[key] ?? values[key] ?? 'default'
}

function isTitleModified(key: string): boolean {
  return settingValue(key) !== 'default'
}

function isLaunchModified(key: keyof LaunchOptions): boolean {
  return config.launch[key] !== boot.defaultLaunch[key]
}

function isFieldModified(key: string): boolean {
  if (key === 'resolution') return config.launch.resolution !== boot.defaultLaunch.resolution
  const def = definitions.get(key)
  if (def && !def.launchOnly) return isTitleModified(key)
  return isLaunchModified(key as keyof LaunchOptions)
}

function dlssFgStackState(): {
  checked: boolean
  dlssReady: boolean
  streamlineReady: boolean
  mfgReady: boolean
  missingIds: string[]
} {
  if (!runtimesChecked || packages.length === 0) {
    return { checked: false, dlssReady: false, streamlineReady: false, mfgReady: false, missingIds: [] }
  }
  const ok = (id: string) => {
    const p = packages.find(pkg => pkg.id === id)
    return !!p && p.status !== 'Missing'
  }
  const dlssReady = ok('dlss')
  const streamlineReady = ok('streamline')
  const mfgReady = ok('mfg')
  const missingIds: string[] = []
  if (!dlssReady) missingIds.push('dlss')
  if (!streamlineReady) missingIds.push('streamline')
  if (!mfgReady) missingIds.push('mfg')
  return { checked: true, dlssReady, streamlineReady, mfgReady, missingIds }
}

/** Contextual dimming rules inspired by Downhill Revived (`when` + `offHint`). */
function getFieldDimState(key: string): { disabled: boolean; offHint?: string } {
  const up = settingValue('upscaler')
  const fg = settingValue('frame_generation')
  const fgOff = fg === 'default' || fg === 'off'
  const gen = settingValue('frame_generator')

  if (key === 'upscaler_mode' || key === 'upscaler_sharpening') {
    if (up === 'off') return { disabled: true, offHint: 'Only when Upscaler is enabled.' }
  }
  if (key === 'dlssPreset' || key === 'ray_reconstruction' || key === 'dlssInt8') {
    if (up === 'off' || up === 'fsr' || up === 'xess') {
      return { disabled: true, offHint: 'Only when Upscaler is set to DLSS or Auto.' }
    }
  }
  if (key === 'upscaler_sharpener') {
    if (up === 'off' || up === 'fsr' || up === 'xess') {
      return { disabled: true, offHint: 'Only when Upscaler is set to DLSS or Auto (FSR/XeSS handle sharpening).' }
    }
    const sharp = settingValue('upscaler_sharpening')
    if (sharp === 'off') {
      return { disabled: true, offHint: 'Turn on Upscaler Sharpening above to choose RCAS or CAS.' }
    }
  }
  if (key === 'frame_generator') {
    if (fgOff) return { disabled: true, offHint: 'Turn on Frame Generation above to choose DLSS, FSR, or XeSS.' }
  }
  if (key === 'useMfgUnlocker') {
    if (fgOff) return { disabled: true, offHint: 'Turn on Frame Generation above to use MFG-Unlocker.' }
    if (gen === 'fsr' || gen === 'xess') return { disabled: true, offHint: 'Only used with DLSS Frame Generation.' }
  }
  return { disabled: false }
}

/* ============================================================================
 * Notices & Instant Auto-Save Persistence
 * ============================================================================ */

function setNotice(text?: unknown, error = false, actions?: NoticeAction[]): void {
  notice = text === undefined || text === '' ? undefined : { text: String(text), error, actions }
  renderNotice()
}

function refineFailureNotice(raw: string): { text: string; actions: NoticeAction[] } {
  const isPagefileOom = /os error 1455|virtual memory \/ pagefile|paging file is too small/i.test(raw)
  const isGpuReset = /0x887a000[567]|gpu driver reset|device removed/i.test(raw)
  const isVramOrOom = !isPagefileOom && /0xc0000409|out of vram/i.test(raw)
  const missingFixes = setupChecks.filter(c => c.fix && c.id !== 'gpu' && c.id !== 'driver')
  const warnings = setupChecks.filter(c => (c.status === 'bad' || c.status === 'warn') && !c.fix)

  const actions: NoticeAction[] = []
  if (missingFixes.length > 0) {
    actions.push({ label: `Apply missing fixes (${missingFixes.length})`, action: 'setup-apply-all', primary: true })
    actions.push({ label: 'Open PC Setup', action: 'notice-open-setup' })
  }

  if (isPagefileOom) {
    const pf = setupChecks.find(c => c.id === 'pagefile')
    if (pf?.fix) {
      return {
        text: `Windows ran out of virtual memory / pagefile (os error 1455): ${pf.detail} Click below to set your pagefile to System Managed, then restart Windows.`,
        actions: [
          { label: 'Set Pagefile to System Managed', action: 'setup-apply-all', primary: true },
          { label: 'Open PC Setup', action: 'notice-open-setup' },
          { label: 'Open Logs Folder', action: 'open-logs' },
        ],
      }
    }
    const detail = pf?.status === 'warn' ? ` ${pf.detail}` : ' Free up 20+ GB on your Windows drive (or add a pagefile on another SSD) and close browsers/heavy apps.'
    return {
      text: `Windows ran out of virtual memory / pagefile (os error 1455): Commit limit was exhausted.${detail}`,
      actions: [
        { label: 'Open PC Setup', action: 'notice-open-setup' },
        { label: 'Open Logs Folder', action: 'open-logs' },
      ],
    }
  }

  if (isGpuReset || isVramOrOom) {
    const code = /0x887a0006/i.test(raw)
      ? '0x887A0006'
      : /0x887a0007/i.test(raw)
        ? '0x887A0007'
        : isVramOrOom
          ? '0xC0000409'
          : '0x887A0005'
    const prefix = isVramOrOom
      ? `Out of VRAM / memory (${code})`
      : `GPU Driver Reset / Device Removed (${code})`

    if (missingFixes.length > 0) {
      const names = missingFixes.map(c => c.title).join(', ')
      return {
        text: `${prefix}: ${missingFixes.length} PC Setup ${missingFixes.length === 1 ? 'fix is' : 'fixes are'} not applied yet (${names}). Apply them below and try again.`,
        actions: [...actions, { label: 'Open Logs Folder', action: 'open-logs' }],
      }
    }

    // All PC Setup fixes are already applied — only suggest settings not yet lowered.
    const tips: string[] = []
    const tex = String(settingValue('texture_detail') ?? 'default').toLowerCase()
    if (tex === 'default' || tex === 'full' || tex === '0') tips.push('lower Texture Detail (-1 or -2)')
    const fg = String(settingValue('frame_generation') ?? 'off').toLowerCase()
    if (fg !== 'off' && fg !== 'default' && fg !== '0') tips.push('try Frame Generation Off')
    const mode = String(settingValue('upscaler_mode') ?? '').toLowerCase()
    if (mode === 'native' || mode === 'ultra quality' || mode === 'quality') {
      tips.push('lower Upscaler Mode to Balanced or Performance')
    }
    if (config.launch.console === 'series-x') {
      tips.push('try Series S profile to cut VRAM usage')
    }
    if (warnings.length > 0) {
      tips.push(`check ${warnings.map(w => w.title).join(', ')} in PC Setup`)
    }
    tips.push('close browsers and overlays (Discord, GeForce Experience, RivaTuner)')

    const nextStep = tips.length > 0 ? `To reduce GPU memory pressure: ${tips.join('; ')}.` : ''
    return {
      text: `${prefix}: your PC Setup checks already pass. ${nextStep} If it keeps happening, share your logs from Open Logs Folder.`,
      actions: [
        { label: 'Open Graphics Settings', action: 'notice-open-graphics', primary: true },
        { label: 'Open Logs Folder', action: 'open-logs' },
      ],
    }
  }

  actions.push({ label: 'Open Logs Folder', action: 'open-logs' })
  return { text: raw, actions }
}

function renderNotice(): void {
  const host = el('notice')
  if (!host) return
  if (!notice) {
    host.hidden = true
    return
  }
  host.hidden = false
  host.classList.toggle('error', notice.error)
  const actionsHtml = notice.actions?.length
    ? `<div class="notice-actions">${notice.actions
        .map(a => `<button type="button" class="btn sm${a.primary ? ' primary' : ''}" data-action="${esc(a.action)}"><span>${esc(a.label)}</span></button>`)
        .join('')}</div>`
    : ''
  host.innerHTML = `<div class="notice-body"><span>${esc(notice.text)}</span>${actionsHtml}</div>
    <button type="button" class="notice-close" data-action="dismiss-notice" aria-label="Dismiss notice">${icons.close}</button>`
}

function flashSaved(label: string): void {
  saveFlashText = label
  window.clearTimeout(saveFlashTimer)
  updateSyncPill()
  saveFlashTimer = window.setTimeout(() => {
    saveFlashText = ''
    updateSyncPill()
  }, 2400)
}

function updateSyncPill(): void {
  const pill = el('settings-sync-pill')
  if (!pill) return
  if (savingCount > 0) {
    pill.classList.add('is-busy')
    pill.innerHTML = `<span class="dot live"></span><span>Saving…</span>`
  } else if (saveFlashText) {
    pill.classList.remove('is-busy')
    pill.innerHTML = `<span class="dot ok"></span><span>${esc(saveFlashText)}</span>`
  } else {
    pill.classList.remove('is-busy')
    pill.innerHTML = `<span class="dot ok"></span><span>Auto-saved</span>`
  }
  pill.classList.toggle('is-flash', savingCount === 0 && !!saveFlashText)
  pill.title = 'Changes save automatically'
}

function saveConfig(flashLabel?: string): Promise<void> {
  const snapshot = structuredClone(config)
  savingCount++
  updateSyncPill()
  const write = configQueue.then(() => invoke<void>('save_config', { config: snapshot }))
  configQueue = write
    .then(() => {
      if (flashLabel) flashSaved(`Saved · ${flashLabel}`)
    })
    .catch(error => setNotice(error, true))
    .finally(() => {
      savingCount = Math.max(0, savingCount - 1)
      updateSyncPill()
    })
  return write
}

function flushSettingWrites(flashLabel?: string): Promise<void> {
  window.clearTimeout(settingFlushTimer)
  settingFlushTimer = undefined
  const batch = { ...pendingSettingWrites }
  const keys = Object.keys(batch)
  if (!keys.length) return settingsQueue
  pendingSettingWrites = {}

  if (!config.paths.dataDir) {
    setNotice('Configure Data Directory in Settings → Game & Paths to save settings.ini.', true)
    return Promise.resolve()
  }

  savingCount++
  settingsRequest++
  updateSyncPill()
  const dataDir = config.paths.dataDir
  const write = settingsQueue.then(() => invoke<Values>('save_settings', { dataDir, changes: batch }))
  settingsQueue = write
    .then(result => {
      values = result
      if (flashLabel) flashSaved(`Saved · ${flashLabel}`)
    })
    .catch(error => {
      setNotice(error, true)
      void refreshSettings()
    })
    .finally(() => {
      savingCount = Math.max(0, savingCount - 1)
      updateSyncPill()
    })
  return settingsQueue
}

function saveTitleSetting(key: string, nextValue: string, label?: string, debounceMs = 0): void {
  if (nextValue === 'default') delete values[key]
  else values[key] = nextValue
  pendingSettingWrites[key] = nextValue

  // Clamp 3x/4x down to 2x when switching to a generator that caps this GPU at 2x.
  if (key === 'frame_generator' && (nextValue === 'fsr' || (nextValue === 'xess' && !isIntelGpu()))) {
    const fg = settingValue('frame_generation')
    if (fg === '3x' || fg === '4x') {
      values.frame_generation = '2x'
      pendingSettingWrites.frame_generation = '2x'
    }
  }

  const readable = label ?? definitions.get(key)?.label ?? key
  const valLabel = nextValue === 'default' ? 'Auto' : formatChoiceLabel(nextValue)
  const flashMsg = `${readable}: ${valLabel}`

  if (debounceMs > 0) {
    window.clearTimeout(settingFlushTimer)
    settingFlushTimer = window.setTimeout(() => {
      void flushSettingWrites(flashMsg)
    }, debounceMs)
  } else {
    void flushSettingWrites(flashMsg)
  }
}

function scheduleColorSave(): void {
  window.clearTimeout(colorSaveTimer)
  colorSaveTimer = window.setTimeout(() => {
    void saveConfig().catch(() => undefined)
  }, 220)
}

/* ============================================================================
 * Live Process Log Parsing (FPS & Shader Prep Counters)
 * ============================================================================ */

function resetLiveMetrics(kind: ProcessKind): void {
  telemetry = { startedAt: Date.now(), fps: null, frameMs: null }
  if (kind === 'shaders') {
    shaderStats = { translated: null, total: null, cached: null, pipelines: null }
    shaderPipelineSum = 0
  }
}

function ingestLogMetrics(line: LogLine): void {
  const text = line.text
  if (process?.active && process.kind === 'play') {
    const fpsMatch = text.match(/\b(\d+(?:\.\d+)?)\s*fps(?:,\s*(\d+(?:\.\d+)?)\s*ms\/frame)?/i)
    if (fpsMatch) {
      const fps = Number.parseFloat(fpsMatch[1])
      if (Number.isFinite(fps)) telemetry.fps = fps
      if (fpsMatch[2]) {
        const ms = Number.parseFloat(fpsMatch[2])
        if (Number.isFinite(ms)) telemetry.frameMs = ms
      }
      updateHeroLiveReadout()
      updateTopbarLiveChip()
    }
  }

  if (process?.active && process.kind === 'shaders') {
    let changed = false
    const prog = text.match(/PROGRESS\s+(\d+)\/(\d+)/i)
    if (prog) {
      shaderStats.translated = Number.parseInt(prog[1], 10)
      shaderStats.total = Number.parseInt(prog[2], 10)
      changed = true
    }
    const progs = text.match(/programs\s+(\d+)\s+translated\s+of\s+(\d+)/i)
    if (progs) {
      shaderStats.translated = Number.parseInt(progs[1], 10)
      shaderStats.total = Number.parseInt(progs[2], 10)
      changed = true
    }
    const cachedKv = text.match(/(?:cached|cache\s*hits?)[=:\s]+(\d+)/i)
    if (cachedKv) {
      shaderStats.cached = Number.parseInt(cachedKv[1], 10)
      changed = true
    } else {
      const dups = text.match(/containers\s+\d+\s+\((\d+)\s+duplicates?\s+skipped\)/i)
      if (dups) {
        shaderStats.cached = Number.parseInt(dups[1], 10)
        changed = true
      }
    }
    const pipeKv = text.match(/pipelines[=:\s]+(\d+)/i)
    if (pipeKv) {
      shaderStats.pipelines = Number.parseInt(pipeKv[1], 10)
      changed = true
    } else {
      const dxilPipe = text.match(/(\d+)\s+pipelines\b/i)
      if (dxilPipe) {
        shaderPipelineSum += Number.parseInt(dxilPipe[1], 10)
        shaderStats.pipelines = shaderPipelineSum
        changed = true
      }
    }
    if (changed) updateShaderDrawer()
  }
}

/* ============================================================================
 * Chrome, Navigation & Live Indicator Updates
 * ============================================================================ */

function getPageTitleHtml(): string {
  if (tab === 'Setup') return esc(t('PC Setup'))
  if (tab !== 'Play') return esc(t(tab))
  if (process?.active && process.kind === 'play') return 'Playing <b>GTA VI</b>'
  if (process?.active && process.kind === 'shaders') return esc(t('Prepare Shaders'))
  if (!ready) return 'Set up <b>MahmoudElhady</b>'
  return esc(t('Ready to play'))
}

function getTopbarSubtitle(): string {
  switch (tab) {
    case 'Play':
      return ready
        ? `MahmoudElhady v${boot?.appVersion ?? ''} · Quick settings save automatically and apply when the game starts.`
        : 'Two steps: point MahmoudElhady at the game and at vodka.exe. Everything else is set up for you.'
    case 'Setup':
      return 'Checks your PC for the usual causes of crashes and low FPS, and fixes them in one click.'
    case 'Settings':
      return 'Synced with settings.ini and the launcher config. Changes save automatically and apply the next time the game starts.'
    case 'Runtimes': {
      const verified = packages.filter(p => p.status === 'Verified').length
      return runtimesChecked
        ? `${verified} / ${packages.length} verified · SHA-256`
        : 'Signed runtimes & MFG-Unlocker'
    }
    case 'Console':
      return `${logLines.length.toLocaleString()} lines captured`
  }
}

function updateTopbarLiveChip(): void {
  const chip = el('topbar-live-chip')
  if (!chip) return
  if (process?.active) {
    chip.hidden = false
    const label = el('topbar-live-label')
    if (label) {
      if (process.kind === 'play') {
        const elapsed = telemetry.startedAt ? formatDuration(Date.now() - telemetry.startedAt) : '00:00'
        const fpsPart = telemetry.fps != null ? ` · ${telemetry.fps.toFixed(0)} FPS` : ''
        label.textContent = `Running ${elapsed}${fpsPart}`
      } else if (process.kind === 'shaders') {
        const pct =
          process.done != null && process.total != null && process.total > 0
            ? ` ${Math.round((Math.min(process.done, process.total) / process.total) * 100)}%`
            : ''
        label.textContent = `Shaders${pct}`
      } else {
        label.textContent = 'NV Profile…'
      }
    }
  } else if (runtimeBusy) {
    chip.hidden = false
    const label = el('topbar-live-label')
    if (label) label.textContent = runtimeProgress?.message ? `Installing · ${runtimeProgress.message}` : 'Installing runtimes…'
  } else {
    chip.hidden = true
  }
}

function updatePaletteTrigger(): void {
  const active = detectActivePreset(config.theme)
  const custom = hasCustomTokenOverrides(config.theme)
  const preset = getPreset(active)
  const resolved = resolveEffectiveTokens(config.theme)
  const nameEl = el('palette-trigger-name')
  const swatchesEl = el('palette-trigger-swatches')
  if (nameEl) nameEl.textContent = custom ? `${preset.name} (Custom)` : preset.name
  if (swatchesEl) {
    swatchesEl.innerHTML = [resolved.bg, resolved.surface, resolved.accent]
      .map(c => `<span class="swatch-dot" style="background:${c}"></span>`)
      .join('')
  }
  for (const btn of document.querySelectorAll<HTMLButtonElement>('.theme-chip[data-preset]')) {
    btn.setAttribute('aria-pressed', String(btn.dataset.preset === active && !custom))
  }
}

function updateChrome(): void {
  for (const btn of document.querySelectorAll<HTMLButtonElement>('[data-tab]')) {
    const selected = btn.dataset.tab === tab
    btn.setAttribute('aria-selected', String(selected))
    btn.tabIndex = selected ? 0 : -1
  }

  const runtimesBadge = el('nav-badge-runtimes')
  if (runtimesBadge) {
    const missing = coreRuntimes().filter(p => p.status !== 'Verified').length
    if (!runtimesChecked || packages.length === 0 || missing === 0) {
      runtimesBadge.hidden = true
    } else {
      runtimesBadge.hidden = false
      runtimesBadge.textContent = String(missing)
    }
  }

  const consoleDot = el('nav-dot-console')
  if (consoleDot) consoleDot.hidden = !process?.active

  const statusDot = el('rail-status-dot')
  const statusText = el('rail-status-text')
  if (statusDot && statusText) {
    statusDot.className = 'dot'
    if (stopping) {
      statusDot.classList.add('warn')
      statusText.textContent = 'Stopping…'
    } else if (process?.active) {
      statusDot.classList.add('live')
      if (process.kind === 'play') {
        const elapsed = telemetry.startedAt ? formatDuration(Date.now() - telemetry.startedAt) : '00:00'
        statusText.textContent = `Running · ${elapsed}`
      } else if (process.kind === 'shaders') {
        const pct =
          process.done != null && process.total != null && process.total > 0
            ? ` · ${Math.round((Math.min(process.done, process.total) / process.total) * 100)}%`
            : ''
        statusText.textContent = `Shaders${pct}`
      } else {
        statusText.textContent = 'NV Profile…'
      }
    } else if (starting) {
      statusDot.classList.add('live')
      statusText.textContent = 'Starting…'
    } else if (updateInstalling) {
      statusDot.classList.add('live')
      statusText.textContent = 'Updating…'
    } else if (runtimeBusy) {
      statusDot.classList.add('live')
      statusText.textContent = 'Installing…'
    } else if (process?.failed) {
      statusDot.classList.add('danger')
      statusText.textContent = 'Last run failed'
    } else if (ready) {
      statusDot.classList.add('ok')
      statusText.textContent = 'Ready to play'
    } else {
      statusDot.classList.add('warn')
      statusText.textContent = 'Setup required'
    }
  }

  const titleEl = el('topbar-title')
  const metaEl = el('topbar-meta')
  if (titleEl) titleEl.innerHTML = getPageTitleHtml()
  if (metaEl) metaEl.textContent = getTopbarSubtitle()
  updateTopbarLiveChip()
  updatePaletteTrigger()

  const quickLaunch = el<HTMLButtonElement>('topbar-launch')
  if (quickLaunch) {
    const isRunning = !!process?.active
    const label = isRunning
      ? stopping
        ? process?.kind === 'play' ? t('Stopping…') : t('Canceling…')
        : process?.kind === 'play' ? t('Stop') : t('Cancel')
      : starting
        ? t('Starting…')
        : t('Play')
    quickLaunch.innerHTML = `${isRunning ? icons.stop : icons.play}<span>${esc(label)}</span>`
    quickLaunch.classList.toggle('is-running', isRunning)
    quickLaunch.disabled = stopping || starting || runtimeBusy || updateInstalling || (!isRunning && !ready)
    quickLaunch.title = !isRunning && !ready ? 'Finish setup on the Play page first' : ''
  }

  updateHeroButtons()
  updateShaderDrawer()
  updateSyncPill()
  drawUpdateUi()

  for (const btn of document.querySelectorAll<HTMLButtonElement>('[data-process]')) {
    btn.disabled = isBusyProcess() || runtimeBusy || updateInstalling || !config.paths.larpExe
  }
  for (const btn of document.querySelectorAll<HTMLButtonElement>('[data-runtime]')) {
    btn.disabled = isBusyProcess() || runtimeBusy || updateInstalling || btn.dataset.unavailable === 'true'
  }
  for (const btn of document.querySelectorAll<HTMLButtonElement>('[data-action="install-dlss-fg"]')) {
    btn.disabled = isBusyProcess() || runtimeBusy || updateInstalling || !config.paths.larpExe
  }
}

/* ============================================================================
 * Shared Control Renderers (Clean Flat Hairline Rows)
 * ============================================================================ */

function formatChoiceLabel(value: string): string {
  if (TITLE_CASE[value]) return TITLE_CASE[value]
  if (/^\d+x\d+$/.test(value)) return value.replace('x', '×')
  return value.charAt(0).toUpperCase() + value.slice(1)
}

function renderSegmentedHtml(
  kind: 'setting' | 'option',
  key: string,
  current: string,
  options: SegmentedOption[],
  disabled = false,
): string {
  return `<div class="segmented" role="radiogroup" aria-label="${esc(key)}">${options
    .map(opt => {
      const pressed = opt.matches ? opt.matches.includes(current) : current === opt.value
      const isDisabled = disabled || Boolean(opt.disabled)
      const titleAttr = opt.title ? ` title="${esc(opt.title)}"` : ''
      return `<button type="button" class="seg-btn" data-seg-kind="${kind}" data-seg-key="${esc(key)}" data-seg-value="${esc(opt.value)}" aria-pressed="${pressed}"${titleAttr}${isDisabled ? ' disabled' : ''}>${esc(t(opt.label))}</button>`
    })
    .join('')}</div>`
}

function formatSliderReadout(
  key: string,
  val: string,
): { text: string; isDefault: boolean; index: number; min: number; max: number; pct: number } {
  if (key === 'upscaler_sharpening') {
    const steps = ['off', '0.1', '0.2', '0.3', '0.4', '0.5', '0.6', '0.7', '0.8', '0.9', '1']
    if (val === 'default') return { text: 'Auto (0.2)', isDefault: true, index: 2, min: 0, max: 10, pct: 20 }
    if (val === 'off') return { text: 'Off', isDefault: false, index: 0, min: 0, max: 10, pct: 0 }
    const idx = Math.max(0, steps.indexOf(val))
    const numeric = Number.parseFloat(val)
    return {
      text: Number.isFinite(numeric) ? numeric.toFixed(1) : val,
      isDefault: false,
      index: idx,
      min: 0,
      max: 10,
      pct: (idx / 10) * 100,
    }
  }
  if (val === 'default') {
    return { text: 'Auto (2.40)', isDefault: true, index: 15, min: 0, max: 30, pct: 50 }
  }
  const num = Number.parseInt(val, 10)
  const clamped = Number.isFinite(num) ? Math.min(30, Math.max(0, num)) : 15
  const gammaVal = (clamped * 0.0533 + 1.6).toFixed(2)
  return {
    text: `${clamped} · ${gammaVal}γ`,
    isDefault: false,
    index: clamped,
    min: 0,
    max: 30,
    pct: (clamped / 30) * 100,
  }
}

function defaultResolutionLabel(): string {
  return isSeriesS()
    ? t('Default ({0} · {1})', '1920×1080', 'Series S')
    : t('Default ({0} · {1})', '3840×2160', 'Series X')
}

function renderResolutionSelectHtml(id: string): string {
  const resDef = definitions.get('resolution')
  const choices = resDef?.choices ?? ['1280x720', '1600x900', '1920x1080', '2560x1440', '3840x2160']
  const current = config.launch.resolution
  const opts: [string, string][] = [
    ['default', defaultResolutionLabel()],
    ...choices.map(c => [c, formatChoiceLabel(c)] as [string, string]),
  ]
  return `
    <div class="select-wrap">
      <select id="${id}" class="select-native" data-option="resolution">
        ${opts.map(([v, l]) => `<option value="${esc(v)}"${current === v ? ' selected' : ''}>${esc(l)}</option>`).join('')}
      </select>
      <span class="select-chevron">${icons.chevron}</span>
    </div>`
}

/** The game asserts at a native render size on Series S, so Native / DLAA is Series X only. */
function isSeriesS(): boolean {
  return config.launch.console === 'series-s'
}

/** A setting's choices as this console can take them. */
function choicesFor(key: string, choices: string[]): string[] {
  return key === 'upscaler_mode' && isSeriesS() ? choices.filter(c => c !== 'native') : choices
}

/** On Series S a saved Native / DLAA becomes Quality. */
function dropNativeOnSeriesS(): void {
  if (isSeriesS() && settingValue('upscaler_mode') === 'native') {
    saveTitleSetting('upscaler_mode', 'quality', 'Upscaler Mode (Native is Series X only)')
  }
}

function renderUpscalerModeSelectHtml(id: string, disabled = false): string {
  const def = definitions.get('upscaler_mode')
  const choices = choicesFor('upscaler_mode', def?.choices ?? ['native', 'ultra quality', 'quality', 'balanced', 'performance', 'ultra performance'])
  const current = settingValue('upscaler_mode')
  const opts: [string, string][] = [
    ['default', 'Auto'],
    ...choices.map(c => [c, formatChoiceLabel(c)] as [string, string]),
  ]
  return `
    <div class="select-wrap">
      <select id="${id}" class="select-native" data-setting="upscaler_mode"${disabled ? ' disabled' : ''}>
        ${opts.map(([v, l]) => `<option value="${esc(v)}"${current === v ? ' selected' : ''}>${esc(l)}</option>`).join('')}
      </select>
      <span class="select-chevron">${icons.chevron}</span>
    </div>`
}

/* ============================================================================
 * PLAY VIEW (First-Run 2-Step Setup OR Ready Quick-Launch + Quick Graphics)
 * ============================================================================ */

// The Play/Stop button lives in the footer (updateChrome); the Play page only shows live stats.
function updateHeroButtons(): void {
  updateHeroLiveReadout()
}

function updateHeroLiveReadout(): void {
  const box = el('hero-telemetry')
  if (!box) return
  const show = !!process?.active && process.kind === 'play'
  box.hidden = !show
  if (!show) return

  const elapsedEl = el('telemetry-elapsed')
  const fpsEl = el('telemetry-fps')
  const msEl = el('telemetry-ms')
  if (elapsedEl) {
    elapsedEl.textContent = telemetry.startedAt ? formatDuration(Date.now() - telemetry.startedAt) : '00:00'
  }
  if (fpsEl) {
    fpsEl.innerHTML = telemetry.fps != null ? `${telemetry.fps.toFixed(1)}<small>fps</small>` : '—'
  }
  if (msEl) {
    msEl.innerHTML = telemetry.frameMs != null ? `${telemetry.frameMs.toFixed(1)}<small>ms</small>` : '—'
  }
}

function updateShaderDrawer(): void {
  const drawer = el('shader-drawer')
  if (!drawer) return
  const show = !!process?.active && process.kind === 'shaders'
  drawer.hidden = !show
  if (!show || !process) return

  const msgEl = el('shader-msg')
  const pctEl = el('shader-pct')
  const track = el('shader-track')
  const fill = el('shader-fill')
  const cTrans = el('shader-c-translated')
  const cCached = el('shader-c-cached')
  const cPipes = el('shader-c-pipelines')
  const cElapsed = el('shader-c-elapsed')
  const cancelBtn = el<HTMLButtonElement>('shader-cancel')

  const done = process.done ?? shaderStats.translated
  const total = process.total ?? shaderStats.total
  const hasDeterminate = done != null && total != null && total > 0
  const pct = hasDeterminate ? Math.min(100, Math.round((Math.min(done, total) / total) * 100)) : null

  if (msgEl) {
    if (hasDeterminate) {
      msgEl.textContent = `Translating shaders · ${done.toLocaleString()} / ${total.toLocaleString()}`
    } else if (!process.message || /^preparing shaders$/i.test(process.message.trim()) || /^starting/i.test(process.message.trim())) {
      msgEl.textContent = 'Scanning game shader archives (~1–2 min on first pass)…'
    } else {
      msgEl.textContent = process.message
    }
  }
  if (cancelBtn) cancelBtn.disabled = stopping

  if (pctEl) pctEl.textContent = pct != null ? `${pct}%` : '…'
  if (track && fill) {
    track.classList.toggle('indeterminate', !hasDeterminate)
    fill.style.width = pct != null ? `${pct}%` : '34%'
  }

  if (cTrans) {
    cTrans.textContent =
      done != null && total != null ? `${done.toLocaleString()} / ${total.toLocaleString()}` : done != null ? done.toLocaleString() : '—'
  }
  if (cCached) cCached.textContent = shaderStats.cached != null ? shaderStats.cached.toLocaleString() : '—'
  if (cPipes) cPipes.textContent = shaderStats.pipelines != null ? shaderStats.pipelines.toLocaleString() : '—'
  if (cElapsed) {
    cElapsed.textContent = telemetry.startedAt ? formatDuration(Date.now() - telemetry.startedAt) : '00:00'
  }
}

function renderFirstRunSetup(): string {
  const step1Done = pathStates.gameDir.state === 'ok'
  const step2Done = pathStates.larpExe.state === 'ok'
  const extraIssue =
    pathStates.dataDir.state !== 'ok'
      ? `Data directory: ${pathStates.dataDir.detail}`
      : pathStates.cacheDir.state !== 'ok'
        ? `Cache directory: ${pathStates.cacheDir.detail}`
        : ''

  return `
    <section class="onboarding-card" aria-label="First-time setup">
      <ol class="setup-steps">
        <li class="setup-step ${step1Done ? 'done' : 'now'}">
          <span class="step-num">${step1Done ? icons.check : '1'}</span>
          <div class="step-copy">
            <strong>Choose your game folder</strong>
            <small class="${pathStates.gameDir.state === 'error' ? 'bad' : ''}">${esc(
              step1Done ? config.paths.gameDir : pathStates.gameDir.state === 'error' ? pathStates.gameDir.detail : 'Folder containing game_scarlett_master.exe',
            )}</small>
          </div>
          <button type="button" class="btn ${step1Done ? 'sm' : 'primary sm'}" data-pick="gameDir">
            ${icons.folder}<span>${step1Done ? 'Change' : 'Choose Folder'}</span>
          </button>
        </li>
        <li class="setup-step ${step2Done ? 'done' : step1Done ? 'now' : ''}">
          <span class="step-num">${step2Done ? icons.check : '2'}</span>
          <div class="step-copy">
            <strong>Locate vodka.exe</strong>
            <small class="${pathStates.larpExe.state === 'error' ? 'bad' : ''}">${esc(
              step2Done ? config.paths.larpExe : pathStates.larpExe.state === 'error' ? pathStates.larpExe.detail : 'Found automatically when placed beside the launcher',
            )}</small>
          </div>
          <button type="button" class="btn ${step2Done ? 'sm' : step1Done ? 'primary sm' : 'sm'}" data-pick="larpExe">
            ${icons.folder}<span>${step2Done ? 'Change' : 'Browse'}</span>
          </button>
        </li>
      </ol>
      ${
        extraIssue
          ? `<div class="setup-extra-issue">
              <span class="dot warn"></span>
              <span>${esc(extraIssue)}</span>
              <button type="button" class="link-btn" data-jump-settings="game">Fix in Game &amp; Paths</button>
            </div>`
          : ''
      }
    </section>`
}

function renderMfgBannerOnPlay(): string {
  if (!isNvidiaGpu()) return ''
  const stack = dlssFgStackState()
  const fgVal = settingValue('frame_generation')
  const fgActive = fgVal !== 'default' && fgVal !== 'off'
  const genVal = settingValue('frame_generator')
  const usingDlssFg = fgActive && genVal !== 'fsr' && genVal !== 'xess'

  if (!stack.checked) return ''

  if (stack.streamlineReady && stack.mfgReady) {
    const enabled = config.launch.useMfgUnlocker
    return `
      <div class="mfg-inline-bar">
        <div class="mfg-inline-info">
          <span class="dot ${enabled ? 'ok' : 'hollow'}"></span>
          <span>
            <strong>MFG-Unlocker v1.7.3</strong>
            <span class="mfg-inline-sub">${
              enabled
                ? usingDlssFg
                  ? 'Active · DLSS Frame Gen unlocked for RTX 20/30/40'
                  : 'Ready · unlocks DLSS Frame Gen (2×–4×) on RTX 20/30/40'
                : 'Installed but turned off'
            }</span>
          </span>
        </div>
        <div class="mfg-inline-actions">
          ${
            !usingDlssFg
              ? `<button type="button" class="btn sm" data-action="apply-best-preset">Enable DLSS FG 2×</button>`
              : ''
          }
          <label class="switch" title="Toggle built-in MFG-Unlocker">
            <input type="checkbox" data-option="useMfgUnlocker"${enabled ? ' checked' : ''}>
            <span class="switch-track"></span>
          </label>
        </div>
      </div>`
  }

  return `
    <div class="mfg-inline-bar is-missing">
      <div class="mfg-inline-info">
        <span class="dot warn"></span>
        <span>
          <strong>Unlock Native DLSS Frame Generation</strong>
          <span class="mfg-inline-sub">Install Streamline + built-in MFG-Unlocker (RTX 20/30/40) — much cleaner than FSR FG.</span>
        </span>
      </div>
      <div class="mfg-inline-actions">
        <button type="button" class="btn sm primary" data-action="install-dlss-fg">
          ${icons.download}<span>Install &amp; Unlock</span>
        </button>
      </div>
    </div>`
}

function renderXessBannerOnPlay(): string {
  if (!runtimesChecked) return ''
  const up = settingValue('upscaler')
  const fg = settingValue('frame_generation')
  const fgActive = fg !== 'default' && fg !== 'off'
  const gen = settingValue('frame_generator')
  const wantsXess = up === 'xess' || (fgActive && gen === 'xess')
  if (!wantsXess) return ''
  const missing = packages.some(pkg => pkg.id === 'xess' && pkg.status === 'Missing')
  if (!missing) return ''
  const unavailable = !config.paths.larpExe
  const disabled = unavailable || runtimeBusy || isBusyProcess() || updateInstalling
  return `
    <div class="mfg-inline-bar is-missing">
      <div class="mfg-inline-info">
        <span class="dot warn"></span>
        <span>
          <strong>Intel XeSS 3.0.2 Runtime Required</strong>
          <span class="mfg-inline-sub">Download verified Intel XeSS SR + Frame Gen + XeLL DLLs in one click.</span>
        </span>
      </div>
      <div class="mfg-inline-actions">
        <button type="button" class="btn sm primary" data-runtime="xess" data-unavailable="${unavailable}"${disabled ? ' disabled' : ''}>
          ${icons.download}<span>Install XeSS</span>
        </button>
      </div>
    </div>`
}

function renderQuickGraphicsInner(): string {
  const up = settingValue('upscaler')
  const fg = settingValue('frame_generation')
  const fgOff = fg === 'default' || fg === 'off'
  const gen = settingValue('frame_generator')

  const row = (label: string, hint: string, control: string): string => `
      <div class="quick-item">
        <div class="quick-copy">
          <span class="quick-label">${label}</span>
          <small class="quick-hint">${hint}</small>
        </div>
        <div class="quick-pair">${control}</div>
      </div>`

  return `
    <div class="quick-grid">
      ${row(
        'Console profile',
        'Which Xbox the game runs as. Series S asks less of the GPU.',
        renderSegmentedHtml('option', 'console', config.launch.console, [
          { value: 'series-s', label: 'Series S' },
          { value: 'series-x', label: 'Series X' },
        ]),
      )}
      ${row(t('Resolution'), t('Size of the game window.'), renderResolutionSelectHtml('quick-resolution'))}
      ${row(
        t('Upscaler'),
        t('Draws at a lower resolution and upscales the picture.'),
        renderSegmentedHtml('setting', 'upscaler', up, segmentedTitleControls.upscaler) +
          renderUpscalerModeSelectHtml('quick-upscaler-mode', up === 'off'),
      )}
      ${row(
        t('Frame generation'),
        !fgOff && gen === 'xess' && !isIntelGpu()
          ? 'Intel XeSS runs at 2× on NVIDIA/AMD (3×/4× require Intel Arc).'
          : !fgOff && gen === 'fsr'
            ? 'AMD FSR inserts 1 generated frame (2×) on any GPU.'
            : 'Inserts generated frames between rendered ones.',
        renderSegmentedHtml('setting', 'frame_generation', fg, frameGenerationOptions()) +
          renderSegmentedHtml('setting', 'frame_generator', gen, segmentedTitleControls.frame_generator, fgOff),
      )}
      ${row(
        'FPS cap',
        'Highest frame rate the game runs at.',
        renderSegmentedHtml('setting', 'frame_rate', settingValue('frame_rate'), segmentedTitleControls.frame_rate),
      )}
    </div>
    ${renderXessBannerOnPlay()}
    ${renderMfgBannerOnPlay()}`
}

function updateQuickGraphics(): void {
  const host = el('quick-graphics-body')
  if (host) host.innerHTML = renderQuickGraphicsInner()
  updateChrome()
}

function renderFactsBarInner(): string {
  const gpuShort = compactGpuName(hardware?.gpu)
  const vram = hardware?.vramBytes != null ? formatBytes(hardware.vramBytes) : ''
  const gpuLine = vram ? `${gpuShort} · ${vram}` : gpuShort
  const gameName = config.paths.gameDir ? baseName(config.paths.gameDir) : 'Not set'
  const verifiedCount = coreRuntimes().filter(p => p.status === 'Verified').length
  const totalCount = coreRuntimes().length || CORE_RUNTIME_IDS.size
  const rtOk = runtimesChecked && verifiedCount === totalCount
  const rtLabel = !runtimesChecked
    ? 'Checking runtimes…'
    : rtOk
      ? `${verifiedCount}/${totalCount} runtimes verified`
      : `${totalCount - verifiedCount} runtime${totalCount - verifiedCount === 1 ? '' : 's'} missing`

  return `
    <span class="fact-item" title="${esc(hardware?.gpu ?? '')}">
      <span class="dot ok"></span>
      <span>${esc(gpuLine)}</span>
    </span>
    <button type="button" class="fact-item clickable" data-jump-settings="game" title="${esc(config.paths.gameDir)}">
      ${icons.folder}
      <span>${esc(gameName)}</span>
    </button>
    <button type="button" class="fact-item clickable" data-tab="Runtimes">
      <span class="dot ${!runtimesChecked ? 'hollow' : rtOk ? 'ok' : 'warn'}"></span>
      <span>${esc(rtLabel)}</span>
    </button>`
}

function updateFactsBar(): void {
  const bar = el('play-facts')
  if (bar) bar.innerHTML = renderFactsBarInner()
}

function renderPlay(): string {
  if (!ready) {
    return `
      <div class="play-stack">
        ${renderFirstRunSetup()}
        <footer class="facts-bar" id="play-facts">${renderFactsBarInner()}</footer>
      </div>`
  }

  return `
    <div class="play-stack">
      <section class="live-panel" id="hero-telemetry" aria-label="Live game stats" hidden>
        <div class="live-stat">
          <span class="live-stat-label">Frame rate</span>
          <span class="live-stat-val" id="telemetry-fps">—</span>
        </div>
        <div class="live-stat">
          <span class="live-stat-label">Frame time</span>
          <span class="live-stat-val" id="telemetry-ms">—</span>
        </div>
        <div class="live-stat">
          <span class="live-stat-label">Session</span>
          <span class="live-stat-val" id="telemetry-elapsed">00:00</span>
        </div>
      </section>
        <div class="shader-drawer" id="shader-drawer" aria-label="Shader preparation" hidden>
          <div class="shader-drawer-top">
            <div class="shader-drawer-title">
              <span class="dot live"></span>
              <span>Preparing Shaders</span>
              <span class="shader-drawer-msg" id="shader-msg">Starting…</span>
            </div>
            <div class="shader-drawer-right">
              <span class="shader-pct" id="shader-pct">…</span>
              <button type="button" class="btn sm" id="shader-cancel" data-action="stop-process">Cancel</button>
            </div>
          </div>
          <div class="progress-track indeterminate" id="shader-track" role="progressbar" aria-label="Shader preparation progress">
            <div class="progress-fill" id="shader-fill"></div>
          </div>
          <dl class="shader-counters">
            <div class="shader-counter"><dt>Translated</dt><dd id="shader-c-translated">—</dd></div>
            <div class="shader-counter"><dt>Cached</dt><dd id="shader-c-cached">—</dd></div>
            <div class="shader-counter"><dt>Pipelines</dt><dd id="shader-c-pipelines">—</dd></div>
            <div class="shader-counter"><dt>Elapsed</dt><dd id="shader-c-elapsed">00:00</dd></div>
          </dl>
        </div>

      <section class="quick-card" aria-label="Quick graphics settings">
        <div class="section-head">
          <h2 class="section-title">Quick settings</h2>
          <button type="button" class="link-btn" data-jump-settings="graphics">
            <span>All settings</span>${icons.arrowRight}
          </button>
        </div>
        <div id="quick-graphics-body">${renderQuickGraphicsInner()}</div>
      </section>

      <footer class="facts-bar" id="play-facts">${renderFactsBarInner()}</footer>
    </div>`
}

/* ============================================================================
 * SETTINGS VIEW (Downhill Revived Style: Clean Tabs, Flat Rows, Auto-Save)
 * ============================================================================ */

function renderTitleSettingRow(def: Definition): string {
  const isRes = def.launchOnly && def.key === 'resolution'
  const current = isRes ? config.launch.resolution : settingValue(def.key)
  const modified = isRes ? isLaunchModified('resolution') : isTitleModified(def.key)
  const dim = getFieldDimState(def.key)
  const id = 'setting-' + def.key
  const desc = dim.disabled && dim.offHint ? dim.offHint : friendlyDescriptions[def.key] ?? def.description

  let controlHtml = ''
  let cellClass = 'setting-control-cell'

  if (!isRes && (def.key === 'upscaler_sharpening' || def.key === 'gamma')) {
    const sl = formatSliderReadout(def.key, current)
    controlHtml = `
      <div class="slider-control">
        <input type="range" id="${id}" class="slider-input ${sl.isDefault ? 'is-default' : ''}"
          data-slider="${esc(def.key)}" min="${sl.min}" max="${sl.max}" step="1" value="${sl.index}"
          style="--fill:${sl.pct}%" aria-label="${esc(def.label)}"${dim.disabled ? ' disabled' : ''}>
        <span class="slider-readout ${sl.isDefault ? 'is-default' : ''}" id="slider-readout-${esc(def.key)}">${esc(sl.text)}</span>
      </div>`
  } else if (!isRes && segmentedTitleControls[def.key]) {
    const segOptions = def.key === 'frame_generation' ? frameGenerationOptions() : segmentedTitleControls[def.key]
    controlHtml = renderSegmentedHtml('setting', def.key, current, segOptions, dim.disabled)
  } else if (!isRes && isBinarySwitchDef(def)) {
    controlHtml = renderSegmentedHtml(
      'setting',
      def.key,
      current,
      [
        { value: 'default', label: 'Auto' },
        { value: 'off', label: 'Off' },
        { value: 'on', label: 'On' },
      ],
      dim.disabled,
    )
  } else {
    cellClass += ' wide'
    const defaultLabel = isRes
      ? defaultResolutionLabel()
      : def.defaultDetail
        ? `${t('Auto')} (${t(formatChoiceLabel(def.defaultDetail))})`
        : t('Auto')
    const opts: [string, string][] = [
      ['default', defaultLabel],
      ...choicesFor(def.key, def.choices).map(choice => [choice, t(formatChoiceLabel(choice))] as [string, string]),
    ]
    const attr = isRes ? 'data-option="resolution"' : `data-setting="${esc(def.key)}"`
    controlHtml = `
      <div class="select-wrap">
        <select id="${id}" class="select-native" ${attr}${dim.disabled ? ' disabled' : ''}>
          ${opts.map(([v, l]) => `<option value="${esc(v)}"${current === v ? ' selected' : ''}>${esc(l)}</option>`).join('')}
        </select>
        <span class="select-chevron">${icons.chevron}</span>
      </div>`
  }

  return `
    <div class="setting-row ${modified ? 'is-modified' : ''} ${dim.disabled ? 'is-dimmed' : ''}" data-row-key="${esc(def.key)}">
      <div class="setting-info">
        <div class="setting-label-row">
          <label class="setting-label" for="${id}">${esc(t(def.label))}</label>
          <span class="mod-dot" title="${esc(t('Modified from default'))}"></span>
        </div>
        <p class="setting-desc">${esc(t(desc))}</p>
      </div>
      <div class="${cellClass}">
        <button type="button" class="btn sm icon-only ghost revert-btn"
          data-revert-kind="${isRes ? 'option' : 'setting'}" data-revert-key="${esc(def.key)}"
          title="Reset ${esc(t(def.label))}" aria-label="Reset ${esc(t(def.label))}"${dim.disabled ? ' disabled' : ''}>${icons.revert}</button>
        ${controlHtml}
      </div>
    </div>`
}

function renderLaunchFieldRow(field: LaunchFieldMeta): string {
  const id = field.control === 'dll' ? 'path-mfgUnlocker' : 'option-' + field.key
  const val = config.launch[field.key]
  const modified = isLaunchModified(field.key)
  const dim = getFieldDimState(field.key)

  let desc = dim.disabled && dim.offHint ? dim.offHint : field.description
  let extraAction = ''

  if (field.key === 'useMfgUnlocker' && !dim.disabled) {
    const stack = dlssFgStackState()
    if (stack.checked) {
      if (stack.streamlineReady && stack.mfgReady) {
        desc = 'MFG-Unlocker v1.7.3 verified — unlocks native DLSS Frame Gen (2×–4×) on RTX 20/30/40.'
      } else {
        desc = 'Requires NVIDIA Streamline + MFG-Unlocker runtimes to unlock DLSS Frame Gen on RTX 20/30/40.'
        extraAction = `<button type="button" class="btn sm primary" data-action="install-dlss-fg">${icons.download}<span>Install</span></button>`
      }
    }
  }

  if (field.control === 'dll') {
    const strVal = String(val ?? '')
    return `
      <div class="setting-row is-path-row ${modified ? 'is-modified' : ''}" data-row-key="${esc(field.key)}">
        <div class="setting-path-head">
          <div class="setting-info">
            <div class="setting-label-row">
              <label class="setting-label" for="${id}">${esc(field.label)}</label>
              <span class="mod-dot" title="Modified from default"></span>
            </div>
            <p class="setting-desc">${esc(desc)}</p>
          </div>
          <button type="button" class="btn sm icon-only ghost revert-btn"
            data-revert-kind="option" data-revert-key="${esc(field.key)}"
            title="Clear ${esc(field.label)}" aria-label="Clear ${esc(field.label)}">${icons.revert}</button>
        </div>
        <div class="path-input-group">
          <input class="input" id="${id}" data-path="mfgUnlocker" spellcheck="false"
            value="${esc(strVal)}" placeholder="Auto · uses built-in mfg/MFGUnlocker.dll" title="${esc(strVal)}">
          ${strVal ? `<button type="button" class="btn sm icon-only ghost" data-clear-path="mfgUnlocker" title="Clear override" aria-label="Clear override">${icons.close}</button>` : ''}
          <button type="button" class="btn sm" data-pick="mfgUnlocker">${icons.folder}<span>Browse</span></button>
        </div>
      </div>`
  }

  let controlHtml = ''
  let cellClass = 'setting-control-cell'

  if (field.control === 'segmented' && field.choices) {
    controlHtml = renderSegmentedHtml(
      'option',
      field.key,
      String(val),
      field.choices.map(([v, l]) => ({ value: v, label: l })),
      dim.disabled,
    )
  } else if (field.control === 'select' && field.choices) {
    cellClass += ' wide'
    controlHtml = `
      <div class="select-wrap">
        <select id="${id}" class="select-native" data-option="${esc(field.key)}"${dim.disabled ? ' disabled' : ''}>
          ${field.choices.map(([v, l]) => `<option value="${esc(v)}"${String(val) === v ? ' selected' : ''}>${esc(t(l))}</option>`).join('')}
        </select>
        <span class="select-chevron">${icons.chevron}</span>
      </div>`
  } else if (field.control === 'toggle') {
    controlHtml = `
      ${extraAction}
      <label class="switch">
        <input id="${id}" type="checkbox" data-option="${esc(field.key)}"${val ? ' checked' : ''}${dim.disabled ? ' disabled' : ''}>
        <span class="switch-track"></span>
      </label>`
  } else {
    cellClass += ' num-cell'
    controlHtml = `
      <div class="num-wrap ${field.unit ? 'has-unit' : ''}">
        <input id="${id}" class="input" type="number" data-option="${esc(field.key)}"
          value="${val == null ? '' : esc(val)}"
          ${field.min != null ? `min="${field.min}"` : ''}
          ${field.max != null ? `max="${field.max}"` : ''}
          step="${field.control === 'integer' ? '1' : 'any'}"
          placeholder="${esc(t(field.placeholder ?? ''))}"${dim.disabled ? ' disabled' : ''}>
        ${field.unit ? `<span class="num-unit">${esc(field.unit)}</span>` : ''}
      </div>`
  }

  return `
    <div class="setting-row ${modified ? 'is-modified' : ''} ${dim.disabled ? 'is-dimmed' : ''}" data-row-key="${esc(field.key)}">
      <div class="setting-info">
        <div class="setting-label-row">
          <label class="setting-label" for="${id}">${esc(t(field.label))}</label>
          <span class="mod-dot" title="${esc(t('Modified from default'))}"></span>
        </div>
        <p class="setting-desc">${esc(t(desc))}</p>
      </div>
      <div class="${cellClass}">
        <button type="button" class="btn sm icon-only ghost revert-btn"
          data-revert-kind="option" data-revert-key="${esc(field.key)}"
          title="Reset ${esc(t(field.label))}" aria-label="Reset ${esc(t(field.label))}"${dim.disabled ? ' disabled' : ''}>${icons.revert}</button>
        ${controlHtml}
      </div>
    </div>`
}

function renderPathSettingRow(key: keyof Paths): string {
  const field = pathFields.find(f => f.key === key)!
  const val = config.paths[key]
  const st = pathStates[key]
  const dotCls = st.state === 'ok' ? 'ok' : st.state === 'optional' ? 'hollow' : 'warn'
  const stateCls = st.state === 'ok' ? 'ok' : st.state === 'optional' ? '' : 'warn'
  const clearBtn =
    field.optional && val
      ? `<button type="button" class="btn sm icon-only ghost" data-clear-path="${field.key}" title="Clear ${esc(field.label)}" aria-label="Clear ${esc(field.label)}">${icons.close}</button>`
      : ''

  return `
    <div class="setting-row is-path-row" data-path-row="${field.key}">
      <div class="setting-path-head">
        <div class="setting-info">
          <div class="setting-label-row">
            <span class="dot ${dotCls}" id="path-dot-${field.key}"></span>
            <label class="setting-label" for="path-${field.key}">${esc(field.label)}</label>
            <span class="path-state-inline ${stateCls}" id="path-state-${field.key}">${esc(st.detail)}</span>
          </div>
          <p class="setting-desc">${esc(field.help)}</p>
        </div>
      </div>
      <div class="path-input-group">
        <input class="input" id="path-${field.key}" data-path="${field.key}" spellcheck="false"
          value="${esc(val)}" placeholder="${esc(field.help)}" title="${esc(val…16393 tokens truncated…runtimeProgress = { id, message: `Installing ${id}…`, bytes: 0, total: null }
      updateChrome()
      drawRuntimeProgress()
      packages = await invoke<Package[]>('install_runtimes', { larpExe, id })
    }
    runtimesChecked = true
    setNotice('Installed and verified DLSS Frame Gen + MFG-Unlocker runtimes.')
  } catch (error) {
    setNotice(error, true)
    await refreshRuntimes(false)
  } finally {
    runtimeBusy = false
    runtimeProgress = undefined
    if (tab === 'Runtimes') renderPane()
    else if (tab === 'Play') {
      updateQuickGraphics()
      updateFactsBar()
    } else if (tab === 'Settings') {
      drawSettingsTabContent()
      updateChrome()
    } else {
      updateChrome()
    }
  }
}

async function runRuntimeAction(act: string, id?: string): Promise<void> {
  if (runtimeBusy || isBusyProcess() || !config.paths.larpExe) return
  let files: string[] = []
  if (act === 'import') {
    const selection = await open({
      title: 'Import runtime files',
      multiple: true,
      filters: [{ name: 'Runtime files', extensions: ['dll', 'zip', 'nupkg', 'txt'] }],
    })
    files = Array.isArray(selection) ? selection : selection ? [selection] : []
    if (!files.length || runtimeBusy || isBusyProcess()) return
  }

  runtimeBusy = true
  runtimeRequest++
  runtimeLoading = false
  runtimeProgress = {
    id: id ?? (act === 'all' ? '' : act),
    message: 'Preparing…',
    bytes: 0,
    total: null,
  }
  updateChrome()
  drawRuntimeProgress()
  setNotice()

  try {
    const larpExe = config.paths.larpExe
    packages =
      act === 'import'
        ? await invoke<Package[]>('import_runtime', { larpExe, id, files })
        : await invoke<Package[]>('install_runtimes', { larpExe, id: act === 'all' ? null : act })
    runtimesChecked = true
    setNotice(act === 'import' ? 'Verified and imported runtime files.' : 'Runtime installation complete.')
  } catch (error) {
    setNotice(error, true)
    await refreshRuntimes(false)
  } finally {
    runtimeBusy = false
    runtimeProgress = undefined
    if (tab === 'Runtimes') renderPane()
    else if (tab === 'Play') {
      updateQuickGraphics()
      updateFactsBar()
    } else if (tab === 'Settings') {
      drawSettingsTabContent()
      updateChrome()
    } else {
      updateChrome()
    }
  }
}

async function openRuntimeFolderDialog(pkgId: string): Promise<void> {
  const root = larpRootDir()
  if (!root) return
  const pkg = packages.find(p => p.id === pkgId)
  const targetDir = pkg && pkg.status !== 'Missing' && pkg.folder ? `${root}\\${pkg.folder}` : root
  try {
    await open({
      title: pkg ? `${pkg.title} — ${targetDir}` : `Runtime Directory — ${root}`,
      directory: true,
      multiple: false,
      defaultPath: targetDir,
    })
  } catch {
    await open({
      title: `Runtime Directory — ${root}`,
      directory: true,
      multiple: false,
      defaultPath: root,
    })
  }
}

/* ============================================================================
 * Settings Mutation & Presets
 * ============================================================================ */

function setLaunchOptionValue(key: keyof LaunchOptions, value: string | boolean | number | null): void {
  Object.assign(config.launch, { [key]: value })
  if (key === 'console') dropNativeOnSeriesS()
  const field = launchFields.find(f => f.key === key)
  const label = key === 'resolution' ? 'Resolution' : field?.label ?? key
  const valStr = typeof value === 'boolean' ? (value ? 'On' : 'Off') : value == null ? 'Default' : formatChoiceLabel(String(value))
  void saveConfig(`${label}: ${valStr}`).catch(() => undefined)
  refreshSettingsViewPreservingFocus()
}

function handleLaunchInput(target: HTMLInputElement | HTMLSelectElement, key: keyof LaunchOptions): void {
  if (!target.reportValidity()) return
  const field = launchFields.find(f => f.key === key)
  let value: string | boolean | number | null = target.value
  if (target instanceof HTMLInputElement) {
    if (target.type === 'checkbox') value = target.checked
    else if (target.type === 'number') value = target.value === '' ? null : target.valueAsNumber
  } else if (key === 'subrenderWorkers') {
    value = Number(target.value)
  }
  if (
    typeof value === 'number' &&
    (!Number.isFinite(value) || (field?.control === 'integer' && !Number.isSafeInteger(value)))
  ) {
    setNotice(`Enter a valid number for ${field?.label ?? key}.`, true)
    return
  }
  setLaunchOptionValue(key, value)
}

function applyBestPreset(): void {
  const nvidia = isNvidiaGpu()
  if (nvidia) {
    config.launch.useMfgUnlocker = true
    void saveConfig('MFG-Unlocker: On').catch(() => undefined)
    pendingSettingWrites.upscaler = 'dlss'
    pendingSettingWrites.upscaler_mode = 'quality'
    pendingSettingWrites.frame_generation = '2x'
    pendingSettingWrites.frame_generator = 'dlss'
    pendingSettingWrites.reflex = 'on'
    values.upscaler = 'dlss'
    values.upscaler_mode = 'quality'
    values.frame_generation = '2x'
    values.frame_generator = 'dlss'
    values.reflex = 'on'
    void flushSettingWrites('DLSS Quality + DLSS FG 2× + Reflex')
  } else {
    pendingSettingWrites.upscaler = 'fsr'
    pendingSettingWrites.upscaler_mode = 'ultra quality'
    pendingSettingWrites.upscaler_sharpening = '0.3'
    pendingSettingWrites.frame_generation = 'off'
    pendingSettingWrites.frame_generator = 'fsr'
    pendingSettingWrites.frame_rate = '60'
    values.upscaler = 'fsr'
    values.upscaler_mode = 'ultra quality'
    values.upscaler_sharpening = '0.3'
    values.frame_generation = 'off'
    values.frame_generator = 'fsr'
    values.frame_rate = '60'
    void flushSettingWrites('FSR Ultra Quality, sharpening 0.3, 60 fps cap, frame generation off')
  }
  refreshSettingsViewPreservingFocus()
}

async function resetActiveSettingsTab(): Promise<void> {
  if (settingsTab === 'keybinds') {
    capturingBind = null
    savingCount++
    updateSyncPill()
    try {
      const payload = await invoke<BindingsPayload>('reset_bindings', {
        bindingsPath: config.paths.bindings,
        gameDir: config.paths.gameDir,
      })
      bindingsState = payload.bindings
      bindingsPath = payload.path
      bindingsExists = payload.exists
      bindingsError = undefined
      if (!config.paths.bindings && payload.path) {
        config.paths.bindings = payload.path
        await invoke<void>('save_config', { config })
      }
      drawSettingsTabContent()
      flashSaved('Keybinds reset')
    } catch (error) {
      setNotice(error, true)
    } finally {
      savingCount = Math.max(0, savingCount - 1)
      updateSyncPill()
    }
    return
  }

  const resetKeys = (keys: string[]) => {
    let launchChanged = false
    for (const key of keys) {
      if (key === 'resolution') {
        config.launch.resolution = boot.defaultLaunch.resolution
        launchChanged = true
        continue
      }
      const def = definitions.get(key)
      if (def && !def.launchOnly) {
        delete values[key]
        pendingSettingWrites[key] = 'default'
      } else if (key in boot.defaultLaunch) {
        Object.assign(config.launch, { [key]: boot.defaultLaunch[key as keyof LaunchOptions] })
        launchChanged = true
      }
    }
    return launchChanged
  }

  let launchChanged = false
  let tabLabel = ''
  if (settingsTab === 'graphics') {
    tabLabel = 'Graphics'
    launchChanged = resetKeys([...graphicsTabFields, ...postfxFields, ...worldFields])
  } else if (settingsTab === 'upscaling') {
    tabLabel = 'Upscaling & Frame Gen'
    launchChanged = resetKeys(upscalingTabFields)
  } else if (settingsTab === 'advanced') {
    tabLabel = 'Advanced'
    const allAdv = [
      ...advancedEngineFields,
      ...advancedOverrideFields,
      ...[...definitions.values()].filter(d => d.advanced).map(d => d.key),
    ]
    launchChanged = resetKeys(allAdv)
    if (config.launch.customEnv && Object.keys(config.launch.customEnv).length > 0) {
      config.launch.customEnv = {}
      launchChanged = true
    }
  }

  drawSettingsTabContent()
  if (launchChanged) await saveConfig(`${tabLabel} reset`)
  await flushSettingWrites(`${tabLabel} reset`)
}

/* ============================================================================
 * PC Setup
 * ============================================================================ */

let setupChecks: SetupCheck[] = []
let setupLoading = false
let setupBusy: string | null = null
let setupResults: Record<string, string> = {}
let saveSources: SaveSource[] | null = null
let savesExtra: string | null = null

/** Mirrors `pcsetup::recommended_preset` (Rust): console and texture detail by VRAM. */
function recommendedPreset(): { console: string; texture: string } | null {
  const gb = (hardware?.vramBytes ?? 0) / 2 ** 30
  if (gb <= 0) return null
  if (gb < 7) return { console: 'series-s', texture: '2 levels down' }
  if (gb < 11) return { console: 'series-s', texture: 'default' }
  return { console: 'series-x', texture: 'default' }
}

async function refreshSetup(): Promise<void> {
  if (setupLoading) return
  setupLoading = true
  if (tab === 'Setup') renderPane()
  try {
    const [checks, saves] = await Promise.all([
      invoke<SetupCheck[]>('pc_checks', {
        config,
        console: config.launch.console,
        texture: settingValue('texture_detail'),
      }),
      config.paths.dataDir
        ? invoke<SaveSource[]>('find_saves', { dataDir: config.paths.dataDir, extra: savesExtra })
        : Promise.resolve([] as SaveSource[]),
    ])
    setupChecks = checks
    saveSources = saves
  } catch (error) {
    setNotice(error, true)
  } finally {
    setupLoading = false
    if (tab === 'Setup') renderPane()
    updateSetupBadge()
  }
}

function updateSetupBadge(): void {
  const badge = el('nav-badge-setup')
  if (!badge) return
  const problems = setupChecks.filter(c => c.status === 'bad' || c.status === 'warn').length
  badge.hidden = problems === 0
  badge.textContent = String(problems)
}

async function applySetupFix(id: string): Promise<boolean> {
  setupBusy = id
  if (tab === 'Setup') renderPane()
  try {
    if (id === 'preset') {
      const preset = recommendedPreset()
      if (preset) {
        if (config.launch.console !== preset.console) {
          config.launch.console = preset.console
          await saveConfig('Console: Series S')
        }
        dropNativeOnSeriesS()
        if (preset.texture !== 'default' && settingValue('texture_detail') !== preset.texture) {
          saveTitleSetting('texture_detail', preset.texture, 'Texture Detail')
          await flushSettingWrites('Recommended settings')
        }
      }
      setupResults[id] = 'Recommended settings applied.'
    } else if (id === 'gpu') {
      await invoke<void>('open_link', { name: 'larpcity-releases' })
    } else if (id === 'driver') {
      await invoke<void>('open_link', { name: 'nvidia-driver' })
    } else {
      setupResults[id] = await invoke<string>('pc_fix', { config, id })
    }
    return true
  } catch (error) {
    setupResults[id] = String(error)
    return false
  } finally {
    setupBusy = null
  }
}

async function applyAllSetupFixes(): Promise<void> {
  // Links (AMD notice, driver page) are not fixes: leave them to their buttons.
  const fixable = setupChecks.filter(c => c.fix && c.id !== 'gpu' && c.id !== 'driver')
  for (const check of fixable) await applySetupFix(check.id)
  await refreshSetup()
  const reboot = fixable.some(c => c.reboot)
  setNotice(reboot ? 'Recommended fixes applied. Restart Windows so the pagefile / GPU scheduling changes take effect.' : 'Recommended fixes applied.')
}

function renderSetupRow(check: SetupCheck): string {
  const dot = check.status === 'ok' ? 'ok' : check.status === 'info' ? 'hollow' : 'warn'
  const label = check.status === 'ok' ? 'OK' : check.status === 'bad' ? 'Fix needed' : check.status === 'warn' ? 'Recommended' : 'Info'
  const busy = setupBusy === check.id
  const result = setupResults[check.id]
  const flags = [check.admin ? 'asks for admin' : '', check.reboot ? 'needs a restart' : ''].filter(Boolean).join(' · ')
  return `
    <article class="runtime-row setup-row" data-status="${esc(check.status)}">
      <div class="runtime-info">
        <div class="runtime-title-line">
          <span class="dot ${dot}"></span>
          <h2 class="runtime-title">${esc(check.title)}</h2>
          <span class="runtime-tag setup-tag-${esc(check.status)}">${label}</span>
        </div>
        <p class="runtime-detail">${esc(check.detail)}</p>
        ${result ? `<p class="runtime-files-note">${esc(result)}</p>` : ''}
      </div>
      <div class="runtime-actions">
        ${
          check.fix
            ? `<button type="button" class="btn sm ${check.status === 'bad' ? 'primary' : ''}" data-action="setup-fix" data-fix="${esc(check.id)}"${busy || setupBusy ? ' disabled' : ''} title="${esc(flags)}">
                ${busy ? icons.refresh : icons.check}<span>${esc(busy ? 'Applying…' : check.fix)}</span>
              </button>`
            : ''
        }
        ${flags && check.fix ? `<span class="setup-flags">${esc(flags)}</span>` : ''}
      </div>
    </article>`
}

function renderSaves(): string {
  if (!config.paths.dataDir) return ''
  const list = saveSources ?? []
  const rows = list.length
    ? list
        .map(src => {
          const when = src.newest ? new Date(src.newest * 1000).toLocaleString() : 'unknown date'
          return `
            <article class="runtime-row">
              <div class="runtime-info">
                <div class="runtime-title-line">
                  <span class="dot ok"></span>
                  <h2 class="runtime-title">${esc(src.label)}</h2>
                  <span class="runtime-tag">${src.slots} save${src.slots === 1 ? '' : 's'}</span>
                </div>
                <p class="runtime-detail">${esc(src.dataDir)} · newest ${esc(when)}</p>
                ${setupResults['saves:' + src.dataDir] ? `<p class="runtime-files-note">${esc(setupResults['saves:' + src.dataDir])}</p>` : ''}
              </div>
              <div class="runtime-actions">
                <button type="button" class="btn sm primary" data-action="saves-import" data-source="${esc(src.dataDir)}"${setupBusy ? ' disabled' : ''}>
                  ${icons.download}<span>Import saves</span>
                </button>
              </div>
            </article>`
        })
        .join('')
    : `<div class="empty-state">${saveSources === null ? 'Looking for LarpCity saves…' : 'No LarpCity saves found automatically. Pick the LarpCity folder (the one with larp.exe or its data folder).'}</div>`
  return `
    <section class="runtimes-header-bar">
      <div class="runtimes-summary">
        <div class="runtimes-summary-top">
          <span class="card-title">Coming from LarpCity?</span>
        </div>
        <div class="runtimes-dir"><span class="runtimes-dir-text">Bring your story saves over. Your current VODKA saves are backed up first, never deleted.</span></div>
      </div>
      <div class="runtimes-top-actions">
        <button type="button" class="btn sm" data-action="saves-browse">${icons.folder}<span>Pick folder</span></button>
      </div>
    </section>
    <section class="card" aria-label="LarpCity saves">${rows}</section>`
}

function renderSetup(): string {
  const problems = setupChecks.filter(c => c.status === 'bad' || c.status === 'warn')
  const fixable = setupChecks.filter(c => c.fix && c.id !== 'gpu' && c.id !== 'driver')
  const needsAdmin = fixable.some(c => c.admin)
  const list = setupChecks.length
    ? setupChecks.map(renderSetupRow).join('')
    : `<div class="empty-state">${setupLoading ? 'Checking your PC…' : 'Press Recheck to check your PC.'}</div>`
  return `
    <div class="runtimes-stack">
      <section class="runtimes-header-bar">
        <div class="runtimes-summary">
          <div class="runtimes-summary-top">
            <span class="card-title">PC Setup</span>
            <span class="readiness-pill">
              <span class="dot ${problems.length ? 'warn' : setupChecks.length ? 'ok' : 'hollow'}"></span>
              <span>${setupLoading ? 'Checking…' : problems.length ? `${problems.length} to look at` : setupChecks.length ? 'All good' : 'Not checked'}</span>
            </span>
          </div>
          <div class="runtimes-dir"><span class="runtimes-dir-text">${needsAdmin ? 'Some fixes ask for administrator approval once. ' : ''}Nothing changes until you press a button.</span></div>
        </div>
        <div class="runtimes-top-actions">
          <button type="button" class="btn sm" data-action="setup-recheck"${setupLoading ? ' disabled' : ''}>${icons.refresh}<span>Recheck</span></button>
          <button type="button" class="btn primary" data-action="setup-apply-all"${!fixable.length || setupBusy || setupLoading ? ' disabled' : ''}>
            ${icons.check}<span>${fixable.length ? `Apply all recommended (${fixable.length})` : 'Nothing to fix'}</span>
          </button>
        </div>
      </section>
      <section class="card" aria-label="PC checks">${list}</section>
      ${renderSaves()}
    </div>`
}

function selectTab(next: Tab, focus = false): void {
  if (tab !== next) {
    tab = next
    if (notice && !notice.error) setNotice()
    renderPane()
    const canvas = el('canvas')
    if (canvas) canvas.scrollTop = 0
    if (tab === 'Settings' || tab === 'Play') void refreshSettings()
    if (tab === 'Runtimes' && !runtimeBusy) void refreshRuntimes()
    if (tab === 'Setup') void refreshSetup()
  }
  if (focus) el('tab-' + next)?.focus()
}

/* ============================================================================
 * Named Actions
 * ============================================================================ */

async function runAction(name: string, triggerBtn?: HTMLButtonElement): Promise<void> {
  switch (name) {
    case 'dismiss-notice':
      setNotice()
      break
    case 'notice-open-setup':
      selectTab('Setup')
      break
    case 'notice-open-graphics':
      settingsTab = 'graphics'
      selectTab('Settings')
      break
    case 'hero-play':
    case 'topbar-launch':
      if (process?.active) await stopProcess()
      else await launchProcess('play')
      break
    case 'stop-process':
      await stopProcess()
      break
    case 'rail-status':
      if (process?.active || process?.failed) selectTab('Console')
      else selectTab('Play')
      break
    case 'open-palette':
      setPaletteOpen(!paletteOpen)
      break
    case 'close-palette':
      setPaletteOpen(false)
      break
    case 'win-min':
      await getCurrentWindow().minimize()
      break
    case 'win-max':
      await getCurrentWindow().toggleMaximize()
      await syncWindowMaxState()
      break
    case 'win-close':
      await getCurrentWindow().close()
      break
    case 'palette-reset': {
      const activePreset = detectActivePreset(config.theme)
      const custom = hasCustomTokenOverrides(config.theme)
      config.theme = custom ? buildThemeForPreset(activePreset) : buildThemeForPreset('ember')
      applyThemeToDocument(config.theme)
      drawPaletteDrawer()
      updatePaletteTrigger()
      await saveConfig()
      break
    }
    case 'palette-copy': {
      const css = formatCssTokensSnippet(config.theme)
      await navigator.clipboard.writeText(css)
      if (triggerBtn) {
        const prev = triggerBtn.innerHTML
        triggerBtn.innerHTML = `${icons.check}<span>Copied</span>`
        window.clearTimeout(copyFeedbackTimer)
        copyFeedbackTimer = window.setTimeout(() => {
          triggerBtn.innerHTML = prev
        }, 1600)
      }
      break
    }
    case 'clear-search': {
      search = ''
      const inp = el<HTMLInputElement>('setting-search')
      if (inp) {
        inp.value = ''
        inp.focus()
      }
      drawSettingsTabContent()
      break
    }
    case 'apply-best-preset':
      applyBestPreset()
      break
    case 'install-dlss-fg': {
      const stack = dlssFgStackState()
      const toInstall = stack.missingIds.length ? stack.missingIds : ['streamline', 'mfg']
      await installRuntimeIds(toInstall)
      if (isNvidiaGpu()) {
        applyBestPreset()
      }
      break
    }
    case 'reload-settings':
      await refreshSettings(true)
      break
    case 'reload-bindings':
      capturingBind = null
      await refreshBindings(true)
      break
    case 'reset-tab':
      await resetActiveSettingsTab()
      break
    case 'refresh-runtimes':
      await refreshRuntimes()
      break
    case 'copy-runtime-dir': {
      const dir = larpRootDir()
      if (!dir) break
      await navigator.clipboard.writeText(dir)
      setNotice('Copied runtime directory path.')
      break
    }
    case 'toggle-autoscroll': {
      autoScroll = !autoScroll
      if (triggerBtn) triggerBtn.setAttribute('aria-pressed', String(autoScroll))
      if (autoScroll) {
        const output = el('log-console')
        if (output) output.scrollTop = output.scrollHeight
        const jump = el('jump-latest')
        if (jump) jump.hidden = true
      }
      break
    }
    case 'jump-latest': {
      autoScroll = true
      const toggleBtn = el('toggle-autoscroll')
      if (toggleBtn) toggleBtn.setAttribute('aria-pressed', 'true')
      const output = el('log-console')
      if (output) output.scrollTop = output.scrollHeight
      const jump = el('jump-latest')
      if (jump) jump.hidden = true
      break
    }
    case 'copy-logs': {
      const visible = filteredLogs()
      if (!visible.length) break
      await navigator.clipboard.writeText(visible.map(formatPlainLog).join(''))
      if (triggerBtn) {
        const prev = triggerBtn.innerHTML
        triggerBtn.innerHTML = `${icons.check}<span>Copied</span>`
        window.setTimeout(() => {
          triggerBtn.innerHTML = prev
        }, 1400)
      }
      break
    }
    case 'clear-logs':
      logLines = []
      updateConsoleFilterCounts()
      appendConsoleLines([], true)
      setNotice()
      break
    case 'open-logs':
      await invoke<void>('open_logs')
      break
    case 'zip-logs': {
      const path = await invoke<string>('zip_logs', { config })
      setNotice(`Report zip saved: ${path}. Attach it to your GitHub issue (nothing was uploaded).`)
      break
    }
    case 'open-link':
      await invoke<void>('open_link', { name: triggerBtn?.dataset.link ?? '' })
      break
    case 'setup-recheck':
      setupResults = {}
      await refreshSetup()
      break
    case 'setup-fix': {
      const id = triggerBtn?.dataset.fix ?? ''
      if (id) {
        await applySetupFix(id)
        await refreshSetup()
      }
      break
    }
    case 'setup-apply-all':
      await applyAllSetupFixes()
      break
    case 'saves-browse': {
      const chosen = await open({ title: 'Select your LarpCity folder', directory: true, multiple: false })
      if (typeof chosen === 'string') {
        savesExtra = chosen
        await refreshSetup()
        if (!(saveSources ?? []).length) setNotice('No saves found in that folder (looked for data\\7952987A\\saves).', true)
      }
      break
    }
    case 'saves-import': {
      const source = triggerBtn?.dataset.source ?? ''
      if (source && config.paths.dataDir) {
        setupBusy = 'saves'
        renderPane()
        try {
          setupResults['saves:' + source] = await invoke<string>('import_saves', { source, dataDir: config.paths.dataDir })
        } catch (error) {
          setupResults['saves:' + source] = String(error)
        } finally {
          setupBusy = null
          renderPane()
        }
      }
      break
    }
    case 'check-update':
      await checkForUpdates(true)
      break
    case 'install-update':
      await installUpdate()
      break
    case 'dismiss-update':
      updateDismissed = true
      drawUpdateUi()
      break
  }
}

/* ============================================================================
 * Auto-Updater (GitHub Releases, git.gtahub.st mirror)
 * ============================================================================ */

function drawUpdateUi(): void {
  const version = boot?.appVersion || '0.2.0'
  const railBtn = el<HTMLButtonElement>('rail-update-btn')
  if (railBtn) {
    railBtn.disabled = updateChecking || updateInstalling
    railBtn.classList.toggle('has-update', Boolean(updateInfo?.updateAvailable))
    if (updateInstalling) {
      railBtn.innerHTML = `<span class="dot live"></span><span class="rail-update-label">Updating…</span>`
    } else if (updateChecking) {
      railBtn.innerHTML = `<span class="rail-update-ver">v${esc(version)}</span><span class="rail-update-label">Checking…</span>`
    } else if (updateInfo?.updateAvailable) {
      railBtn.innerHTML = `<span class="dot live"></span><span class="rail-update-label">Update v${esc(updateInfo.latestVersion)}</span>`
      railBtn.title = `MahmoudElhady v${updateInfo.latestVersion} is available — click to install`
    } else {
      railBtn.innerHTML = `<span class="rail-update-ver">v${esc(version)}</span><span class="rail-update-label">Check updates</span>`
      railBtn.title = `MahmoudElhady v${version} — check for updates`
    }
  }

  const banner = el('update-banner')
  if (!banner) return
  const show = updateInstalling || (Boolean(updateInfo?.updateAvailable) && !updateDismissed)
  banner.hidden = !show
  if (!show) return

  if (updateInstalling) {
    const p = updateProgress
    const msg = p?.message || 'Preparing update…'
    const hasTotal = p?.total != null && p.total > 0
    const pct = hasTotal ? Math.min(100, Math.round((p!.bytes / p!.total!) * 100)) : null
    const detail =
      p?.stage === 'downloading' && hasTotal
        ? `${formatBytes(p.bytes)} / ${formatBytes(p.total!)} (${pct}%)`
        : p?.stage === 'downloading' && p.bytes > 0
          ? formatBytes(p.bytes)
          : ''
    banner.innerHTML = `
      <div class="update-banner-head">
        <div class="update-banner-copy">
          <strong>${esc(msg)}</strong>
          ${detail ? `<small>${esc(detail)}</small>` : ''}
        </div>
      </div>
      <div class="update-banner-track${pct == null ? ' indeterminate' : ''}">
        <div class="update-banner-fill" style="width:${pct ?? 35}%"></div>
      </div>`
    return
  }

  if (updateInfo?.updateAvailable) {
    const sizeText = updateInfo.assetSize ? ` · ${formatBytes(updateInfo.assetSize)}` : ''
    const busy = isBusyProcess() || runtimeBusy
    banner.innerHTML = `
      <div class="update-banner-head">
        <div class="update-banner-copy">
          <strong>VODKA v${esc(updateInfo.latestVersion)} is available</strong>
          <small>Installed v${esc(updateInfo.currentVersion)}${esc(sizeText)} · Verified with SHA-256 from ${esc(updateInfo.source ?? 'GitHub')}</small>
        </div>
        <div class="update-banner-actions">
          <button type="button" class="btn sm ghost" data-action="dismiss-update">Later</button>
          <button type="button" class="btn sm primary" data-action="install-update"${busy ? ' disabled' : ''}>
            <span>Update &amp; Restart</span>
          </button>
        </div>
      </div>`
  }
}

async function checkForUpdates(manual: boolean): Promise<void> {
  if (updateChecking || updateInstalling) return
  if (manual && updateInfo?.updateAvailable && updateDismissed) {
    updateDismissed = false
    drawUpdateUi()
    return
  }
  updateChecking = true
  drawUpdateUi()
  try {
    const info = await invoke<UpdateInfo>('check_update')
    updateInfo = info
    if (info.updateAvailable) {
      updateDismissed = false
    } else if (manual) {
      setNotice(`MahmoudElhady v${info.currentVersion} is up to date.`)
    }
  } catch (error) {
    if (manual) setNotice(error, true)
  } finally {
    updateChecking = false
    drawUpdateUi()
  }
}

async function installUpdate(): Promise<void> {
  if (updateInstalling) return
  if (isBusyProcess()) {
    setNotice('Stop MahmoudElhady before installing an update.', true)
    return
  }
  if (runtimeBusy) {
    setNotice('Wait for runtime installation to finish before updating.', true)
    return
  }
  updateInstalling = true
  updateDismissed = false
  updateProgress = { stage: 'checking', message: 'Starting update…', bytes: 0, total: null }
  updateChrome()
  try {
    await invoke<UpdateInfo>('install_update', { larpExe: config.paths.larpExe })
  } catch (error) {
    updateInstalling = false
    updateProgress = undefined
    setNotice(error, true)
    updateChrome()
  }
}

/* ============================================================================
 * Event Delegation & Keyboard Navigation
 * ============================================================================ */

function wireEvents(): void {
  app.addEventListener('click', async event => {
    const target = event.target as HTMLElement

    if (target.id === 'drawer-backdrop') {
      setPaletteOpen(false)
      return
    }

    const button = target.closest<HTMLButtonElement>('button')
    if (!button) return

    try {
      if (button.dataset.uiScale) {
        writeUiScale(button.dataset.uiScale)
        for (const b of document.querySelectorAll<HTMLButtonElement>('[data-ui-scale]')) {
          b.setAttribute('aria-pressed', String(b.dataset.uiScale === button.dataset.uiScale))
        }
        await applyUiScale()
        return
      } else if (button.dataset.kbCancel) {
        capturingBind = null
        drawSettingsTabContent()
        return
      } else if (button.dataset.kbBindEsc) {
        commitCapturedKey('Esc')
        return
      } else if (button.dataset.kbCapture) {
        const action = button.dataset.kbCapture
        const index = button.dataset.kbIndex !== undefined ? Number.parseInt(button.dataset.kbIndex, 10) : null
        capturingBind = { action, index: Number.isNaN(index as number) ? null : index }
        drawSettingsTabContent()
        return
      } else if (button.dataset.kbRemove && button.dataset.kbIndex !== undefined && bindingsState) {
        const action = button.dataset.kbRemove
        const idx = Number.parseInt(button.dataset.kbIndex, 10)
        const list = [...(bindingsState.keys[action] ?? [])]
        if (idx >= 0 && idx < list.length) {
          list.splice(idx, 1)
          bindingsState.keys[action] = list
          drawSettingsTabContent()
          void persistBindings('Keybind removed')
        }
        return
      } else if (button.dataset.envPresetKey) {
        const key = button.dataset.envPresetKey.toUpperCase()
        const val = button.dataset.envPresetVal ?? '1'
        const prev = { ...(config.launch.customEnv ?? {}) }
        const env = { ...prev }
        if (env[key] === val) {
          delete env[key]
          config.launch.customEnv = env
          drawSettingsTabContent()
          void saveConfig(`Removed ${key}`).catch(() => {
            config.launch.customEnv = prev
            drawSettingsTabContent()
          })
        } else {
          env[key] = val
          config.launch.customEnv = env
          drawSettingsTabContent()
          void saveConfig(`${key}=${val}`).catch(() => {
            config.launch.customEnv = prev
            drawSettingsTabContent()
          })
        }
        return
      } else if (button.dataset.envRemove) {
        const key = button.dataset.envRemove
        const prev = { ...(config.launch.customEnv ?? {}) }
        const env = { ...prev }
        delete env[key]
        config.launch.customEnv = env
        drawSettingsTabContent()
        void saveConfig(`Removed ${key}`).catch(() => {
          config.launch.customEnv = prev
          drawSettingsTabContent()
        })
        return
      } else if (button.dataset.action === 'add-custom-env') {
        const keyEl = el<HTMLInputElement>('custom-env-key')
        const valEl = el<HTMLInputElement>('custom-env-val')
        const key = (keyEl?.value ?? '').trim().toUpperCase()
        const val = (valEl?.value ?? '').trim()
        if (!key || !/^[A-Za-z0-9_]{1,128}$/.test(key)) {
          setNotice(t('Invalid variable name (use letters, digits, underscores).'), true)
          keyEl?.focus()
          return
        }
        const reservedEnvKeys = new Set([
          'PATH',
          'PATHEXT',
          'SYSTEMROOT',
          'WINDIR',
          'COMSPEC',
          'APPDATA',
          'LOCALAPPDATA',
          'USERPROFILE',
          'TEMP',
          'TMP',
          'LARP_GAME_DIR',
          'LARP_DATA_DIR',
          'LARP_CACHE_DIR',
          'LARP_SHADER_REPLACE',
          'LARP_MFG_UNLOCKER',
          'LARP_DLSS_PATH',
          'LARP_FSR_PATH',
          'LARP_XESS_PATH',
          'LARP_STREAMLINE_DIR',
          'LARP_MNK_BINDINGS',
        ])
        if (reservedEnvKeys.has(key)) {
          setNotice(`Cannot override managed or system environment variable: ${key}`, true)
          keyEl?.focus()
          return
        }
        if (/[\0\r\n]/.test(val)) {
          setNotice(`Invalid environment variable value for ${key}`, true)
          valEl?.focus()
          return
        }
        const prev = { ...(config.launch.customEnv ?? {}) }
        const env: Values = {}
        for (const [existingKey, existingVal] of Object.entries(prev)) {
          if (existingKey.toUpperCase() !== key) env[existingKey] = existingVal
        }
        env[key] = val
        config.launch.customEnv = env
        drawSettingsTabContent()
        void saveConfig(`${key}=${val}`).catch(() => {
          config.launch.customEnv = prev
          drawSettingsTabContent()
        })
        return
      } else if (button.dataset.kbPreset && bindingsState) {
        const preset = button.dataset.kbPreset
        if (preset === 'standard') {
          bindingsState.keys['A'] = ['Space', 'Enter']
          bindingsState.keys['B'] = ['Ctrl', 'Backspace']
          bindingsState.keys['X'] = ['R', 'X']
          bindingsState.keys['LS'] = ['Shift']
          bindingsState.keys['View'] = ['V', 'M']
          bindingsState.keys['Sprint'] = []
          bindingsState.sprintMode = 'hold'
          drawSettingsTabContent()
          void persistBindings('Applied Default (GTA VI Standard) preset')
        } else if (preset === 'classic') {
          bindingsState.keys['A'] = ['Shift', 'Enter']
          bindingsState.keys['B'] = ['R', 'Backspace']
          bindingsState.keys['X'] = ['Space', 'X']
          bindingsState.keys['LS'] = ['Ctrl']
          bindingsState.keys['View'] = ['V', 'M']
          bindingsState.keys['Sprint'] = []
          bindingsState.sprintMode = 'tap'
          drawSettingsTabContent()
          void persistBindings('Applied Classic preset')
        }
        return
      } else if (button.dataset.kbSprint && bindingsState) {
        bindingsState.sprintMode = button.dataset.kbSprint as SprintMode
        drawSettingsTabContent()
        void persistBindings('Sprint mode saved')
        return
      } else if (button.dataset.kbPrompts && bindingsState) {
        bindingsState.prompts = button.dataset.kbPrompts as PromptStyle
        drawSettingsTabContent()
        void persistBindings('Button prompts saved')
        return
      } else if (button.dataset.kbAutocenter && bindingsState) {
        bindingsState.vehicleAutoCenter = button.dataset.kbAutocenter as AutoCenterMode
        drawSettingsTabContent()
        void persistBindings('Vehicle auto-center saved')
        return
      } else if (button.dataset.jumpSettings) {
        capturingBind = null
        settingsTab = button.dataset.jumpSettings as SettingsTab
        selectTab('Settings')
      } else if (button.dataset.tab) {
        capturingBind = null
        selectTab(button.dataset.tab as Tab)
      } else if (button.dataset.settingsTab) {
        capturingBind = null
        settingsTab = button.dataset.settingsTab as SettingsTab
        drawSettingsTabContent()
        const canvas = el('canvas')
        if (canvas) canvas.scrollTop = 0
      } else if (button.dataset.action) {
        await runAction(button.dataset.action, button)
      } else if (button.dataset.pick) {
        await pickPath(button.dataset.pick as keyof Paths | 'mfgUnlocker')
      } else if (button.dataset.clearPath) {
        await changePath(button.dataset.clearPath as keyof Paths | 'mfgUnlocker', '')
      } else if (button.dataset.process) {
        await launchProcess(button.dataset.process as ProcessKind)
      } else if (button.dataset.runtime) {
        await runRuntimeAction(button.dataset.runtime, button.dataset.package)
      } else if (button.dataset.openRuntimeFolder !== undefined) {
        await openRuntimeFolderDialog(button.dataset.openRuntimeFolder)
      } else if (button.dataset.segKind && button.dataset.segKey && button.dataset.segValue !== undefined) {
        const kind = button.dataset.segKind
        const key = button.dataset.segKey
        const val = button.dataset.segValue
        if (kind === 'setting') {
          saveTitleSetting(key, val)
          refreshSettingsViewPreservingFocus()
        } else {
          setLaunchOptionValue(key as keyof LaunchOptions, val)
        }
      } else if (button.dataset.revertKind && button.dataset.revertKey) {
        const kind = button.dataset.revertKind
        const key = button.dataset.revertKey
        if (kind === 'setting') {
          saveTitleSetting(key, 'default')
          refreshSettingsViewPreservingFocus()
        } else if (key === 'mfgUnlocker') {
          await changePath('mfgUnlocker', '')
        } else {
          const defVal = boot.defaultLaunch[key as keyof LaunchOptions]
          setLaunchOptionValue(key as keyof LaunchOptions, defVal as string | number | boolean | null)
        }
      } else if (button.dataset.logFilter) {
        logFilter = button.dataset.logFilter as LogFilter
        for (const b of document.querySelectorAll<HTMLButtonElement>('[data-log-filter]')) {
          b.setAttribute('aria-pressed', String(b.dataset.logFilter === logFilter))
        }
        appendConsoleLines(logLines, true)
      } else if (button.dataset.preset) {
        const nextPreset = button.dataset.preset as PresetId
        config.theme = buildThemeForPreset(nextPreset)
        applyThemeToDocument(config.theme)
        drawPaletteDrawer()
        updatePaletteTrigger()
        await saveConfig()
      }
    } catch (error) {
      setNotice(error, true)
    }
  })

  app.addEventListener('change', event => {
    const target = event.target as HTMLInputElement | HTMLSelectElement
    if (target.dataset.launcherLanguage) {
      const nextLang = setLanguage(target.value) as Language
      config.language = nextLang
      syncShellTranslations()
      renderPane()
      updateChrome()
      void saveConfig(t('Launcher Language')).catch(() => undefined)
    } else if (target.dataset.path) {
      void changePath(target.dataset.path as keyof Paths | 'mfgUnlocker', target.value.trim())
    } else if (target.dataset.setting) {
      saveTitleSetting(target.dataset.setting, target.value)
      refreshSettingsViewPreservingFocus()
    } else if (target.dataset.option) {
      handleLaunchInput(target, target.dataset.option as keyof LaunchOptions)
    } else if (target.dataset.kbBool && bindingsState) {
      const key = target.dataset.kbBool as
        | 'nativeAim'
        | 'invertY'
        | 'menuMouse'
        | 'keyboardDriving'
        | 'nativeActions'
        | 'wheelWeaponSwitch'
      bindingsState[key] = (target as HTMLInputElement).checked
      void persistBindings('Saved')
    } else if (target.dataset.kbNum && bindingsState) {
      const key = target.dataset.kbNum as 'aimSensitivity' | 'sensitivity'
      const parsed = Number.parseFloat(target.value)
      if (Number.isFinite(parsed) && parsed > 0) {
        bindingsState[key] =
          key === 'aimSensitivity'
            ? Math.min(0.05, Math.max(0.00005, parsed))
            : Math.min(5, Math.max(0.005, parsed))
        drawSettingsTabContent()
        void persistBindings('Sensitivity saved')
      } else {
        target.value = String(bindingsState[key])
      }
    } else if (target.dataset.envVal) {
      const key = target.dataset.envVal
      const prev = { ...(config.launch.customEnv ?? {}) }
      if (/[\0\r\n]/.test(target.value)) {
        setNotice(`Invalid environment variable value for ${key}`, true)
        target.value = prev[key] ?? ''
        return
      }
      const env = { ...prev, [key]: target.value }
      config.launch.customEnv = env
      void saveConfig(`${key}=${target.value}`).catch(() => {
        config.launch.customEnv = prev
        drawSettingsTabContent()
      })
    } else if (target.dataset.swatchHex) {
      const token = target.dataset.swatchHex
      if (!isValidHex(target.value)) {
        const resolved = resolveEffectiveTokens(config.theme)
        target.value = resolved[token]
        target.removeAttribute('aria-invalid')
      }
    }
  })

  app.addEventListener('input', event => {
    const target = event.target as HTMLInputElement

    if (target.id === 'setting-search') {
      if (!search.trim()) untestedOpen = !!el<HTMLDetailsElement>('advanced-disclosure')?.open
      search = target.value
      const caret = target.selectionStart
      drawSettingsTabContent()
      const nextInp = el<HTMLInputElement>('setting-search')
      if (nextInp) {
        nextInp.focus()
        if (caret != null) nextInp.setSelectionRange(caret, caret)
      }
    } else if (target.dataset.slider) {
      const key = target.dataset.slider
      const idx = Number.parseInt(target.value, 10)
      if (key === 'upscaler_sharpening') {
        const steps = ['off', '0.1', '0.2', '0.3', '0.4', '0.5', '0.6', '0.7', '0.8', '0.9', '1']
        saveTitleSetting(key, steps[idx] ?? 'default', undefined, 180)
        syncSliderInPlace(key)
      } else if (key === 'gamma') {
        saveTitleSetting(key, String(idx), undefined, 180)
        syncSliderInPlace(key)
      }
    } else if (target.dataset.kbRange && bindingsState) {
      const key = target.dataset.kbRange as 'aimSensitivity' | 'sensitivity'
      const parsed = Number.parseFloat(target.value)
      if (Number.isFinite(parsed) && parsed > 0) {
        bindingsState[key] = parsed
        const min = Number.parseFloat(target.min)
        const max = Number.parseFloat(target.max)
        const pct = Math.max(0, Math.min(100, ((parsed - min) / (max - min)) * 100))
        target.style.setProperty('--fill', `${pct}%`)
        const numInput = document.querySelector<HTMLInputElement>(`input[data-kb-num="${key}"]`)
        if (numInput) numInput.value = String(parsed)
        scheduleBindingsSave('Sensitivity saved')
      }
    } else if (target.dataset.swatchPicker) {
      const key = target.dataset.swatchPicker
      const isCore = CORE_TOKEN_KEYS.includes(key as (typeof CORE_TOKEN_KEYS)[number])
      applyTokenColorChange(key, target.value, isCore)
    } else if (target.dataset.kbBool && bindingsState) {
      const key = target.dataset.kbBool as
        | 'nativeAim'
        | 'invertY'
        | 'menuMouse'
        | 'keyboardDriving'
        | 'nativeActions'
        | 'wheelWeaponSwitch'
      bindingsState[key] = (target as HTMLInputElement).checked
      void persistBindings('Saved')
    } else if (target.dataset.kbNum && bindingsState) {
      const key = target.dataset.kbNum as 'aimSensitivity' | 'sensitivity'
      const parsed = Number.parseFloat(target.value)
      if (Number.isFinite(parsed) && parsed > 0) {
        bindingsState[key] =
          key === 'aimSensitivity'
            ? Math.min(0.05, Math.max(0.00005, parsed))
            : Math.min(5, Math.max(0.005, parsed))
        drawSettingsTabContent()
        void persistBindings('Sensitivity saved')
      } else {
        target.value = String(bindingsState[key])
      }
    } else if (target.dataset.swatchHex) {
      const key = target.dataset.swatchHex
      if (isValidHex(target.value)) {
        const isCore = CORE_TOKEN_KEYS.includes(key as (typeof CORE_TOKEN_KEYS)[number])
        applyTokenColorChange(key, target.value, isCore)
      } else {
        target.setAttribute('aria-invalid', 'true')
      }
    }
  })

  app.addEventListener(
    'toggle',
    event => {
      const target = event.target as HTMLElement
      if (target.id === 'palette-tokens-disclosure') {
        tokensOpen = (target as HTMLDetailsElement).open
      } else if (target.id === 'advanced-disclosure') {
        untestedOpen = (target as HTMLDetailsElement).open
      } else if (target.id === 'kb-look-disclosure') {
        lookKeysOpen = (target as HTMLDetailsElement).open
      }
    },
    true,
  )

  document.addEventListener(
    'keydown',
    event => {
      if (capturingBind) {
        event.preventDefault()
        event.stopPropagation()
        if (event.key === 'Escape') {
          capturingBind = null
          drawSettingsTabContent()
          return
        }
        const token = domKeyToToken(event)
        if (token) commitCapturedKey(token)
        return
      }
      if (event.key === 'Escape' && paletteOpen) {
        event.preventDefault()
        setPaletteOpen(false)
        return
      }

    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 'k') {
      event.preventDefault()
      settingsTab = 'advanced'
      if (tab !== 'Settings') selectTab('Settings')
      else drawSettingsTabContent()
      el<HTMLInputElement>('setting-search')?.focus()
      return
    }

    if (!(event.target instanceof HTMLElement) || !event.target.closest('.rail-nav[role="tablist"]')) return
    const tabIds = TABS.map(t => t.id)
    const index = tabIds.indexOf(tab)
    switch (event.key) {
      case 'ArrowUp':
      case 'ArrowLeft':
        selectTab(tabIds[(index + tabIds.length - 1) % tabIds.length], true)
        break
      case 'ArrowDown':
      case 'ArrowRight':
        selectTab(tabIds[(index + 1) % tabIds.length], true)
        break
      case 'Home':
        selectTab(tabIds[0], true)
        break
      case 'End':
        selectTab(tabIds[tabIds.length - 1], true)
        break
      default:
        return
    }
    event.preventDefault()
  }, true)

  document.addEventListener(
    'mousedown',
    event => {
      if (!capturingBind) return
      const target = event.target as HTMLElement | null
      if (target?.closest('[data-kb-cancel], [data-kb-bind-esc]')) return
      event.preventDefault()
      event.stopPropagation()
      const token = mouseButtonToToken(event.button)
      if (token) commitCapturedKey(token)
    },
    true,
  )

  document.addEventListener(
    'contextmenu',
    event => {
      if (capturingBind) {
        event.preventDefault()
      }
    },
    true,
  )

  document.addEventListener(
    'wheel',
    event => {
      if (!capturingBind || event.deltaY === 0) return
      event.preventDefault()
      event.stopPropagation()
      commitCapturedKey(event.deltaY < 0 ? 'WheelUp' : 'WheelDown')
    },
    { capture: true, passive: false },
  )

  window.addEventListener('focus', () => {
    void refreshSettings()
  })

  window.setInterval(() => {
    if (!document.hidden && (tab === 'Settings' || tab === 'Play')) {
      void refreshSettings()
    }
  }, 2500)

  window.setInterval(() => {
    if (!process?.active || !telemetry.startedAt) return
    updateTopbarLiveChip()
    updateHeroLiveReadout()
    updateShaderDrawer()
    const statusText = el('rail-status-text')
    if (statusText && process.kind === 'play') {
      statusText.textContent = `Running · ${formatDuration(Date.now() - telemetry.startedAt)}`
    }
  }, 1000)
}

/* ============================================================================
 * Shell Bootstrap
 * ============================================================================ */

/* ============================================================================
 * UI Scale: the whole page zooms with the window (like a console launcher), so a
 * maximized window on a big screen gets bigger type and controls instead of empty
 * space. Design size 1040x700 = 100 %. A fixed scale can be picked in Appearance.
 * ============================================================================ */

const UI_SCALE_KEY = 'vodka.uiScale'
const UI_SCALE_CHOICES: [string, string][] = [
  ['auto', 'Auto'],
  ['0.9', '90%'],
  ['1', '100%'],
  ['1.15', '115%'],
  ['1.3', '130%'],
]
let appliedZoom = 0

function readUiScale(): string {
  try {
    const value = localStorage.getItem(UI_SCALE_KEY)
    return value && UI_SCALE_CHOICES.some(([v]) => v === value) ? value : 'auto'
  } catch {
    return 'auto'
  }
}

function writeUiScale(value: string): void {
  try {
    localStorage.setItem(UI_SCALE_KEY, value)
  } catch {
    // storage unavailable: the choice lasts for this session only
  }
}

async function autoUiZoom(): Promise<number> {
  try {
    const win = getCurrentWindow()
    const [size, factor] = await Promise.all([win.innerSize(), win.scaleFactor()])
    const fit = Math.min(size.width / factor / 1040, size.height / factor / 700)
    return Math.min(1.5, Math.max(0.85, Math.round(fit * 20) / 20))
  } catch {
    return 1
  }
}

async function applyUiScale(): Promise<void> {
  const pref = readUiScale()
  const zoom = pref === 'auto' ? await autoUiZoom() : Number(pref)
  if (!Number.isFinite(zoom) || Math.abs(zoom - appliedZoom) < 0.001) return
  appliedZoom = zoom
  try {
    await getCurrentWebview().setZoom(zoom)
  } catch {
    // outside Tauri (vite dev in a browser): CSS zoom is close enough
    document.documentElement.style.zoom = String(zoom)
  }
}

function renderUiScaleControl(): string {
  const current = readUiScale()
  return `<div class="segmented" role="radiogroup" aria-label="Interface size">${UI_SCALE_CHOICES.map(
    ([value, label]) =>
      `<button type="button" class="seg-btn" data-ui-scale="${value}" aria-pressed="${value === current}">${label}</button>`,
  ).join('')}</div>`
}

async function syncWindowMaxState(): Promise<void> {
  try {
    const maximized = await getCurrentWindow().isMaximized()
    const frame = el('app-frame')
    if (frame) frame.classList.toggle('is-maximized', maximized)
    const btn = el<HTMLButtonElement>('win-max-btn')
    if (btn) {
      btn.innerHTML = maximized ? icons.winRestore : icons.winMax
      btn.setAttribute('aria-label', maximized ? 'Restore window' : 'Maximize window')
      btn.title = maximized ? 'Restore' : 'Maximize'
    }
  } catch {
    // Ignore when running outside Tauri window context
  }
}

function syncShellTranslations(): void {
  for (const item of TABS) {
    const labelEl = document.querySelector<HTMLElement>(`#tab-${item.id} .nav-label`)
    if (labelEl) labelEl.textContent = t(item.label)
  }
  const fluxerTitle = document.querySelector<HTMLElement>('.rail-link.fluxer strong')
  if (fluxerTitle) fluxerTitle.textContent = t('Join Fluxer')
  const fluxerSub = document.querySelector<HTMLElement>('.rail-link.fluxer small')
  if (fluxerSub) fluxerSub.textContent = t('MahmoudElhady Community')
  const kofiTitle = document.querySelector<HTMLElement>('.rail-link.kofi strong')
  if (kofiTitle) kofiTitle.textContent = t('Support MahmoudElhady')
  const kofiSub = document.querySelector<HTMLElement>('.rail-link.kofi small')
  if (kofiSub) kofiSub.textContent = t('Buy me a Ko-fi')
  const updateLabel = document.querySelector<HTMLElement>('#rail-update-btn .rail-update-label')
  if (updateLabel && !updateInfo?.updateAvailable && !updateInstalling) {
    updateLabel.textContent = t('Check updates')
  }
  const shadersSpan = document.querySelector<HTMLElement>('.actionbar [data-process="shaders"] span')
  if (shadersSpan) shadersSpan.textContent = t('Prepare Shaders')
  const drawerTitle = document.querySelector<HTMLElement>('.drawer-head-title span')
  if (drawerTitle) drawerTitle.textContent = t('Palette Studio')
}

function mountShell(): void {
  app.innerHTML = `
    <div class="app-frame" id="app-frame">
      <div class="titlebar" data-tauri-drag-region>
        <div class="win-controls" aria-label="Window controls">
          <button type="button" class="win-btn" data-action="win-min" title="Minimize" aria-label="Minimize window">${icons.winMin}</button>
          <button type="button" class="win-btn" id="win-max-btn" data-action="win-max" title="Maximize" aria-label="Maximize window">${icons.winMax}</button>
          <button type="button" class="win-btn close" data-action="win-close" title="Close" aria-label="Close window">${icons.winClose}</button>
        </div>
      </div>

      <div class="shell">
        <aside class="rail" aria-label="Launcher navigation">
          <div class="wordmark" data-tauri-drag-region aria-label="MahmoudElhady Edition">
            <span class="wordmark-name" data-tauri-drag-region>MahmoudElhady</span>
            <span class="wordmark-by" data-tauri-drag-region>by skuza</span>
          </div>
          <nav class="rail-nav" role="tablist" aria-orientation="vertical" aria-label="Primary views">
            ${TABS.map(
              item => `
              <button type="button" class="nav-item" id="tab-${item.id}" role="tab"
                data-tab="${item.id}" aria-controls="pane" aria-selected="${item.id === tab}">
                ${item.icon}
                <span class="nav-label">${item.label}</span>
                <span class="nav-meta">
                  ${item.id === 'Runtimes' ? '<span class="nav-pill" id="nav-badge-runtimes" hidden>0</span>' : ''}
                  ${item.id === 'Setup' ? '<span class="nav-pill" id="nav-badge-setup" hidden>0</span>' : ''}
                  ${item.id === 'Console' ? '<span class="dot live" id="nav-dot-console" hidden></span>' : ''}
                </span>
              </button>`,
            ).join('')}
          </nav>
          <div class="rail-footer">
            <button type="button" class="rail-update-btn" id="rail-update-btn" data-action="check-update" title="Check for updates (vodka-rdna on GitHub)">
              <span class="rail-update-ver">v0.2.0</span>
              <span class="rail-update-label">Check updates</span>
            </button>
          </div>
        </aside>

        <div class="workspace">
          <main class="canvas" id="canvas">
            <div class="canvas-inner">
              <header class="page-head">
                <h1 class="page-title" id="topbar-title">Play</h1>
                <p class="page-meta" id="topbar-meta"></p>
              </header>
              <div class="update-banner" id="update-banner" role="region" aria-label="MahmoudElhady update" hidden></div>
              <div class="notice" id="notice" role="status" hidden></div>
              <div id="pane" role="tabpanel"></div>
            </div>
          </main>
        </div>
      </div>

      <footer class="actionbar">
        <button type="button" class="foot-status" data-action="rail-status" title="Show details">
          <span class="dot" id="rail-status-dot"></span>
          <span class="rail-status-text" id="rail-status-text" aria-live="polite">Initializing…</span>
          <span class="live-chip" id="topbar-live-chip" hidden>
            <span class="dot live"></span>
            <span class="live-chip-label" id="topbar-live-label"></span>
          </span>
        </button>
        <button type="button" class="btn text" data-process="shaders" title="Translate and cache the game's shaders ahead of play">
          ${icons.shaders}<span>Prepare Shaders</span>
        </button>
        <button type="button" class="btn primary btn-launch" id="topbar-launch" data-action="topbar-launch">
          ${icons.play}<span>Play</span>
        </button>
      </footer>
    </div>

    <div class="drawer-backdrop" id="drawer-backdrop"></div>
    <aside class="palette-drawer" id="palette-drawer" role="dialog" aria-label="Palette Studio" aria-hidden="true">
      <div class="drawer-head">
        <span class="drawer-head-title">${icons.palette}<span>Palette Studio</span></span>
        <button type="button" class="btn sm icon-only ghost" data-action="close-palette" aria-label="Close Palette Studio">${icons.close}</button>
      </div>
      <div class="drawer-body" id="palette-drawer-body"></div>
      <div class="drawer-foot">
        <button type="button" class="btn sm" id="palette-reset-btn" data-action="palette-reset">Reset</button>
        <button type="button" class="btn sm primary" data-action="palette-copy">${icons.copy}<span>Copy CSS Tokens</span></button>
      </div>
    </aside>`
}

async function main(): Promise<void> {
  mountShell()
  boot = await invoke<Bootstrap>('bootstrap')
  config = boot.config
  setLanguage(config.language)
  syncShellTranslations()
  definitions = new Map(boot.definitions.map(def => [def.key, def]))

  await Promise.all([
    listen<ProcessStatus>('process-status', ({ payload }) => {
      const wasActive = !!process?.active
      process = payload
      if (process.active && !wasActive) resetLiveMetrics(process.kind)
      if (!process.active) {
        stopping = false
        telemetry.startedAt = null
        if (process.failed && process.message) {
          const refined = refineFailureNotice(process.message)
          setNotice(refined.text, true, refined.actions)
        } else {
          setNotice(process.message, process.failed)
        }
        if (process.kind === 'play') void refreshSettings()
      }
      updateChrome()
    }),
    listen<LogLine[]>('process-log', ({ payload }) => {
      const ts = formatTimestamp()
      const currentKind = process?.kind
      const stamped: StoredLogLine[] = payload.map(line => {
        ingestLogMetrics(line)
        const looksShader =
          currentKind === 'shaders' ||
          /^(?:PROGRESS |programs\s+\d+|containers\s+\d+|DXIL\s+|replaced\s+\d+)/i.test(line.text.trim())
        return {
          ...line,
          category: looksShader ? 'shaders' : 'game',
          timestamp: ts,
        }
      })
      logLines.push(...stamped)
      if (logLines.length > MAX_LOG_LINES) {
        logLines.splice(0, logLines.length - MAX_LOG_LINES)
      }
      updateConsoleFilterCounts()
      if (tab === 'Console') appendConsoleLines(stamped)
    }),
    listen<RuntimeProgress>('runtime-progress', ({ payload }) => {
      runtimeProgress = payload
      updateTopbarLiveChip()
      if (tab === 'Runtimes') drawRuntimeProgress()
    }),
    listen<UpdateProgress>('update-progress', ({ payload }) => {
      updateProgress = payload
      drawUpdateUi()
    }),
  ])

  applyThemeToDocument(config.theme)
  wireEvents()
  renderPane()
  void syncWindowMaxState()
  void applyUiScale()
  window.addEventListener('resize', () => {
    void syncWindowMaxState()
    void applyUiScale()
  })

  if (boot.notice) {
    setNotice(boot.notice + '\n' + boot.configPath, true)
  }

  void refreshReady()
  void refreshSettings()
  void refreshBindings()
  if (config.paths.larpExe) {
    void refreshRuntimes(false)
  }
  drawUpdateUi()
  window.setTimeout(() => {
    void checkForUpdates(false)
  }, 1200)

  // First start: open PC Setup once so new users see the recommended fixes.
  let setupSeen = true
  try {
    setupSeen = localStorage.getItem('vodka.setupSeen') === '1'
    localStorage.setItem('vodka.setupSeen', '1')
  } catch {
    // No storage: skip the first-run jump.
  }
  if (!setupSeen) selectTab('Setup')
  else void refreshSetup()

  void invoke<Hardware>('hardware_info')
    .then(result => {
      hardware = result
      if (tab === 'Play') {
        updateFactsBar()
        updateQuickGraphics()
      } else if (tab === 'Settings' && settingsTab === 'upscaling') {
        drawSettingsTabContent()
      }
      const meta = el('topbar-meta')
      if (meta && tab === 'Play') meta.textContent = getTopbarSubtitle()
    })
    .catch(error => setNotice(error, true))
}

void main().catch(error => setNotice(error, true))
