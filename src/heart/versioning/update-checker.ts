// semver's index loads the whole package; these load one function each.
import gt from "semver/functions/gt"
const semver = { gt }
import { emitNervesEvent } from "../../nerves/runtime"

export interface UpdateCheckerDeps {
  fetchRegistryJson: () => Promise<unknown>
  distTag: string
}

export interface CheckForUpdateResult {
  available: boolean
  latestVersion?: string
  error?: string
  /** Release sources that did not answer, when the lookup knows. */
  unanswered?: string[]
}

export interface StartUpdateCheckerOptions {
  currentVersion: string
  intervalMs?: number
  onUpdate?: (result: CheckForUpdateResult) => void | Promise<void>
  deps: UpdateCheckerDeps
}

const DEFAULT_INTERVAL_MS = 30 * 60 * 1000 // 30 minutes
// 5 s: #4992 2026-12-29, room for a second address after one that never answers (connect-time.ts), where 3 s had none; derived
export const CLI_UPDATE_CHECK_TIMEOUT_MS = 5_000
export const DAEMON_UPDATE_CHECK_TIMEOUT_MS = 10_000
export const CLI_UPDATE_DIST_TAG = "latest"
export const NPMJS_DIST_TAGS_URL = "https://registry.npmjs.org/-/package/@ouro.bot%2fcli/dist-tags"

export interface FetchNpmDistTagsOptions {
  fetchImpl?: typeof fetch
  timeoutMs?: number
  url?: string
}

/**
 * Fetches only the package's dist-tags (~30 bytes) over native HTTP with a
 * bounded timeout instead of downloading the multi-megabyte full packument or
 * spawning an `npm` subprocess.
 */
export async function fetchNpmDistTagsRegistryJson(
  options: FetchNpmDistTagsOptions = {},
): Promise<{ "dist-tags": Record<string, string> }> {
  const fetchImpl = options.fetchImpl ?? fetch
  const timeoutMs = options.timeoutMs ?? DAEMON_UPDATE_CHECK_TIMEOUT_MS
  const url = options.url ?? NPMJS_DIST_TAGS_URL
  const response = await fetchImpl(url, {
    signal: AbortSignal.timeout(timeoutMs),
    headers: { accept: "application/json", "user-agent": "ouro-update-checker" },
  })
  if (!response.ok) {
    throw new Error(`HTTP ${response.status}`)
  }
  const raw = (await response.json()) as Record<string, unknown> | null
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    throw new Error("registry dist-tags response is not an object")
  }
  const nested = raw["dist-tags"]
  const source = nested && typeof nested === "object" && !Array.isArray(nested)
    ? nested as Record<string, unknown>
    : raw
  const distTags: Record<string, string> = {}
  for (const [tag, value] of Object.entries(source)) {
    if (typeof value === "string") {
      distTags[tag] = value
    }
  }
  return { "dist-tags": distTags }
}

export async function checkForUpdate(
  currentVersion: string,
  deps: UpdateCheckerDeps,
): Promise<CheckForUpdateResult> {
  emitNervesEvent({
    component: "daemon",
    event: "daemon.update_check",
    message: "checking for update",
    meta: { currentVersion, distTag: deps.distTag },
  })

  let registryData: Record<string, unknown>
  try {
    registryData = (await deps.fetchRegistryJson()) as Record<string, unknown>
  } catch (err) {
    const errorMessage = err instanceof Error ? err.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(err)
    return { available: false, error: errorMessage }
  }

  const distTags = registryData?.["dist-tags"] as Record<string, string> | undefined
  if (!distTags) {
    return { available: false, error: "registry response missing dist-tags" }
  }

  const latestVersion = distTags[deps.distTag]
  if (!latestVersion) {
    return { available: false, error: `dist-tag "${deps.distTag}" not found in registry` }
  }

  const available = semver.gt(latestVersion, currentVersion)

  emitNervesEvent({
    component: "daemon",
    event: "daemon.update_check_result",
    message: available ? "update available" : "no update available",
    meta: { currentVersion, latestVersion, available },
  })

  return { available, latestVersion }
}

let _intervalId: ReturnType<typeof setInterval> | null = null

export function startUpdateChecker(options: StartUpdateCheckerOptions): void {
  const intervalMs = options.intervalMs ?? DEFAULT_INTERVAL_MS

  emitNervesEvent({
    component: "daemon",
    event: "daemon.update_checker_start",
    message: "starting update checker",
    meta: { intervalMs, currentVersion: options.currentVersion },
  })

  _intervalId = setInterval(() => {
    void (async () => {
      const result = await checkForUpdate(options.currentVersion, options.deps)
      if (result.available && options.onUpdate) {
        await options.onUpdate(result)
      }
    })().catch((err) => {
      emitNervesEvent({
        component: "daemon",
        event: "daemon.update_checker_error",
        level: "warn",
        message: "update checker tick failed",
        meta: { reason: err instanceof Error ? err.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(err) },
      })
    })
  }, intervalMs)
}

export function stopUpdateChecker(): void {
  if (_intervalId) {
    clearInterval(_intervalId)
    _intervalId = null
  }
  // `_end` (not `_stop`) to satisfy the nerves audit's start/end pairing
  // rule — counterpart to `daemon.update_checker_start` above.
  emitNervesEvent({
    component: "daemon",
    event: "daemon.update_checker_end",
    message: "stopping update checker",
    meta: {},
  })
}
