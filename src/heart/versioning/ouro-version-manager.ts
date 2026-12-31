import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"

export interface OuroVersionManagerDeps {
  homeDir?: string
  readlinkSync?: (p: string) => string
  unlinkSync?: (p: string) => void
  symlinkSync?: (target: string, p: string) => void
  renameSync?: (from: string, to: string) => void
  existsSync?: (p: string) => boolean
  mkdirSync?: (p: string, options?: fs.MakeDirectoryOptions) => void
  readdirSync?: (p: string, options: { withFileTypes: true }) => fs.Dirent[]
  readFileSync?: (p: string, encoding: BufferEncoding) => string
  rmSync?: (p: string, options?: fs.RmOptions) => void
}

/** Maximum number of installed CLI versions to retain after pruning. */
export const DEFAULT_RETAIN_VERSIONS = 5

const INSTALLED_RUNTIME_PACKAGE_PAYLOAD_PATHS = [
  "assets",
  "dist",
  "RepairGuide.ouro",
  "SerpentGuide.ouro",
  "skills",
  "changelog.json",
  "package.json",
]

const INSTALLED_RUNTIME_TEXT_EXTENSIONS = new Set([
  ".cjs",
  ".css",
  ".html",
  ".js",
  ".json",
  ".md",
  ".mjs",
  ".txt",
])

const BLOCKED_INSTALLED_RUNTIME_TEXT_SIGNATURES = [
  {
    label: "removed BlueBubbles timeout notice",
    base64: "bGl2ZSBpTWVzc2FnZSB0dXJuIHRpbWVkIG91dDsgSSBjYXB0dXJlZCBpdCBmb3IgcmVjb3ZlcnkgaW5zdGVhZCBvZiBzaWxlbnRseSBoYW5naW5n",
  },
]

export interface InstalledVersionActivationValidation {
  ok: boolean
  version: string
  packageRoot: string
  violations: string[]
  message: string
}

export function getOuroCliHome(homeDir?: string): string {
  /* v8 ignore next -- dep default: tests always inject @preserve */
  const home = homeDir ?? os.homedir()
  return path.join(home, ".ouro-cli")
}

export function getCurrentVersion(deps: Pick<OuroVersionManagerDeps, "homeDir" | "readlinkSync">): string | null {
  const cliHome = getOuroCliHome(deps.homeDir)
  /* v8 ignore next -- dep default: tests always inject @preserve */
  const readlinkSync = deps.readlinkSync ?? fs.readlinkSync
  try {
    const target = readlinkSync(path.join(cliHome, "CurrentVersion"))
    return path.basename(target)
  } catch {
    return null
  }
}

export function getPreviousVersion(deps: Pick<OuroVersionManagerDeps, "homeDir" | "readlinkSync">): string | null {
  const cliHome = getOuroCliHome(deps.homeDir)
  /* v8 ignore next -- dep default: tests always inject @preserve */
  const readlinkSync = deps.readlinkSync ?? fs.readlinkSync
  try {
    const target = readlinkSync(path.join(cliHome, "previous"))
    return path.basename(target)
  } catch {
    return null
  }
}

/**
 * The version `previous` names when it is no longer installed, or null. `forget` removes the link, which must name only
 * an installed version; the caller records the name first, so `ouro rollback` can still download it.
 */
export function getMissingPrevious(homeDir?: string): { version: string; forget: () => void } | null {
  const version = getPreviousVersion({ homeDir })
  const cliHome = getOuroCliHome(homeDir)
  if (!version || fs.existsSync(path.join(cliHome, "versions", version))) return null
  return {
    version,
    forget: () => {
      fs.rmSync(path.join(cliHome, "previous"), { force: true })
      emitNervesEvent({ component: "daemon", event: "daemon.cli_missing_previous_forgotten", message: "removed the link to a previous version that is no longer installed", meta: { version } })
    },
  }
}

export function buildChangelogCommand(previousVersion: string | null, currentVersion: string | null): string | null {
  if (!previousVersion || !currentVersion || previousVersion === currentVersion) {
    return null
  }
  return `ouro changelog --from ${previousVersion}`
}

export function listInstalledVersions(deps: Pick<OuroVersionManagerDeps, "homeDir" | "readdirSync">): string[] {
  const cliHome = getOuroCliHome(deps.homeDir)
  /* v8 ignore next -- dep default: tests always inject @preserve */
  const readdirSync = deps.readdirSync ?? ((p: string, opts: { withFileTypes: true }) => fs.readdirSync(p, opts))
  try {
    const entries = readdirSync(path.join(cliHome, "versions"), { withFileTypes: true })
    return entries.filter((e) => e.isDirectory()).map((e) => e.name)
  } catch {
    return []
  }
}

export function validateInstalledVersionForActivation(
  version: string,
  deps: Pick<OuroVersionManagerDeps, "homeDir" | "existsSync" | "readdirSync" | "readFileSync"> = {},
): InstalledVersionActivationValidation {
  const cliHome = getOuroCliHome(deps.homeDir)
  /* v8 ignore start -- dep defaults: tests inject @preserve */
  const existsSync = deps.existsSync ?? fs.existsSync
  const readdirSync = deps.readdirSync ?? ((p: string, opts: { withFileTypes: true }) => fs.readdirSync(p, opts))
  const readFileSync = deps.readFileSync ?? fs.readFileSync
  /* v8 ignore stop */
  const packageRoot = path.join(cliHome, "versions", version, "node_modules", "@ouro.bot", "cli")
  const packageJsonPath = path.join(packageRoot, "package.json")

  if (!existsSync(packageJsonPath)) {
    const message = `installed runtime ${version} is missing its @ouro.bot/cli package; run 'ouro up' to restore the current release`
    emitNervesEvent({
      component: "daemon",
      event: "daemon.cli_version_activation_blocked",
      message: "blocked CLI version activation",
      meta: { version, packageRoot, reason: "missing-package" },
      level: "warn",
    })
    return { ok: false, version, packageRoot, violations: ["missing @ouro.bot/cli package"], message }
  }

  const violations = findBlockedInstalledRuntimePayloadText(packageRoot, { existsSync, readdirSync, readFileSync })
  if (violations.length === 0) {
    return { ok: true, version, packageRoot, violations, message: "installed runtime package passed activation guard" }
  }

  const message = `installed runtime ${version} contains blocked package assets (${violations.join(", ")}); run 'ouro up' to stay on the current release`
  emitNervesEvent({
    component: "daemon",
    event: "daemon.cli_version_activation_blocked",
    message: "blocked CLI version activation",
    meta: { version, packageRoot, reason: "blocked-package-assets", violations },
    level: "warn",
  })
  return { ok: false, version, packageRoot, violations, message }
}

function findBlockedInstalledRuntimePayloadText(
  packageRoot: string,
  deps: Required<Pick<OuroVersionManagerDeps, "existsSync" | "readdirSync" | "readFileSync">>,
): string[] {
  const violations: string[] = []
  const blockedText = BLOCKED_INSTALLED_RUNTIME_TEXT_SIGNATURES.map((signature) => ({
    label: signature.label,
    text: Buffer.from(signature.base64, "base64").toString("utf8"),
  }))

  for (const payloadPath of INSTALLED_RUNTIME_PACKAGE_PAYLOAD_PATHS) {
    const absolutePath = path.join(packageRoot, payloadPath)
    if (!deps.existsSync(absolutePath)) continue
    collectBlockedTextViolations(packageRoot, absolutePath, payloadPath, blockedText, deps, violations)
  }

  return violations.sort()
}

function collectBlockedTextViolations(
  packageRoot: string,
  absolutePath: string,
  relativePath: string,
  blockedText: Array<{ label: string; text: string }>,
  deps: Required<Pick<OuroVersionManagerDeps, "existsSync" | "readdirSync" | "readFileSync">>,
  violations: string[],
): void {
  let entries: fs.Dirent[] | null = null
  try {
    entries = deps.readdirSync(absolutePath, { withFileTypes: true })
  } catch {
    entries = null
  }

  if (entries !== null) {
    for (const entry of entries) {
      const childRelativePath = `${relativePath}/${entry.name}`
      if (entry.isDirectory()) {
        collectBlockedTextViolations(packageRoot, path.join(absolutePath, entry.name), childRelativePath, blockedText, deps, violations)
      } else if (entry.isFile()) {
        inspectInstalledRuntimePayloadFile(packageRoot, childRelativePath, blockedText, deps, violations)
      }
    }
    return
  }

  inspectInstalledRuntimePayloadFile(packageRoot, relativePath, blockedText, deps, violations)
}

function inspectInstalledRuntimePayloadFile(
  packageRoot: string,
  relativePath: string,
  blockedText: Array<{ label: string; text: string }>,
  deps: Pick<OuroVersionManagerDeps, "readFileSync">,
  violations: string[],
): void {
  if (!INSTALLED_RUNTIME_TEXT_EXTENSIONS.has(path.extname(relativePath))) return

  let content = ""
  try {
    content = deps.readFileSync!(path.join(packageRoot, relativePath), "utf8")
  } catch (error) {
    const reason = error instanceof Error ? error.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(error)
    violations.push(`${relativePath} could not be inspected: ${reason}`)
    return
  }

  for (const blocked of blockedText) {
    if (content.includes(blocked.text)) {
      violations.push(`${relativePath} contains ${blocked.label}`)
    }
  }
}

export function activateVersion(version: string, deps: Pick<OuroVersionManagerDeps, "homeDir" | "readlinkSync" | "unlinkSync" | "symlinkSync" | "renameSync" | "existsSync">): void {
  const cliHome = getOuroCliHome(deps.homeDir)
  /* v8 ignore start -- dep defaults: tests always inject @preserve */
  const readlinkSync = deps.readlinkSync ?? fs.readlinkSync
  const unlinkSync = deps.unlinkSync ?? fs.unlinkSync
  const symlinkSync = deps.symlinkSync ?? fs.symlinkSync
  const renameSync = deps.renameSync ?? fs.renameSync
  const existsSync = deps.existsSync ?? fs.existsSync
  /* v8 ignore stop */
  const currentVersionPath = path.join(cliHome, "CurrentVersion")
  const previousPath = path.join(cliHome, "previous")
  const newTarget = path.join(cliHome, "versions", version)

  emitNervesEvent({
    component: "daemon",
    event: "daemon.cli_version_activate",
    message: "activating CLI version",
    meta: { version },
  })

  // Read old CurrentVersion target (may not exist)
  let oldTarget: string | null = null
  try {
    oldTarget = readlinkSync(currentVersionPath)
  } catch {
    // No current version — first install
  }

  // The new link is made first: with no room for it, nothing here has changed yet.
  const tempPath = `${currentVersionPath}.next-${process.pid}`
  try {
    unlinkSync(tempPath)
  } catch {
    // No leftover from an earlier interrupted swap.
  }
  symlinkSync(newTarget, tempPath)

  // Update previous symlink to point to old current
  if (oldTarget) {
    try {
      unlinkSync(previousPath)
    } catch {
      // previous symlink may not exist yet
    }
    symlinkSync(oldTarget, previousPath)
  }

  // Swap CurrentVersion atomically: rename the new link over the old one, so a
  // process killed mid-swap never leaves the machine without a CurrentVersion.
  try {
    renameSync(tempPath, currentVersionPath)
  } catch {
    // rename cannot replace a real directory; fall back to unlink + link.
    try {
      unlinkSync(tempPath)
    } catch {
      // Already gone.
    }
    if (existsSync(currentVersionPath)) {
      unlinkSync(currentVersionPath)
    }
    symlinkSync(newTarget, currentVersionPath)
  }
}

/**
 * Compare two version strings of the form `0.1.0-alpha.{n}`. Returns
 * positive when `a` is newer, negative when `b` is newer, 0 when equal.
 *
 * The harness only ships `0.1.0-alpha.{n}` versions today; this comparator
 * extracts the numeric tail and falls back to a lexicographic compare for
 * any version that doesn't match the pattern (so unexpected version
 * formats sort consistently rather than throwing).
 */
/**
 * True when `version` is `floor` or a release after it. Anything that cannot be
 * ordered by release number (such as the "unknown" a daemon shows when it
 * reports no version) is never taken for a newer release.
 */
export function cliVersionAtLeast(version: string, floor: string): boolean {
  if (version === floor) return true
  const versionMatch = /alpha\.(\d+)$/.exec(version)
  const floorMatch = /alpha\.(\d+)$/.exec(floor)
  return Boolean(versionMatch && floorMatch && compareCliVersions(version, floor) > 0)
}

export function compareCliVersions(a: string, b: string): number {
  const aMatch = /alpha\.(\d+)/.exec(a)
  const bMatch = /alpha\.(\d+)/.exec(b)
  if (aMatch && bMatch) {
    const aN = parseInt(aMatch[1]!, 10)
    const bN = parseInt(bMatch[1]!, 10)
    return aN - bN
  }
  // Fallback: lexicographic. Both-mismatched and one-mismatched cases land
  // here. Predictable, even if not strictly semver-correct.
  if (a < b) return -1
  if (a > b) return 1
  return 0
}

/**
 * Identify which installed CLI versions can be safely deleted, given a
 * retention policy. Pure: takes the full version list and the protected
 * (current/previous) versions, returns the versions to delete.
 *
 * Keeps `retain` versions in all, in this order:
 *   - the active version (CurrentVersion symlink target), always;
 *   - a version that is installed and waits for its switch, always;
 *   - the previous version (previous symlink target). It goes only when a
 *     version waits and `retain` leaves no third place; `ouro rollback` then
 *     downloads it again;
 *   - the most recent others.
 *
 * Exported so tests can pin the policy without shelling out to a real fs.
 */
export function selectVersionsToPrune(
  installedVersions: string[],
  protectedVersions: { current: string | null; previous: string | null; waiting?: string | null },
  retain: number = DEFAULT_RETAIN_VERSIONS,
): string[] {
  const { current, waiting, previous } = protectedVersions
  const installed = (versions: Array<string | null | undefined>) => [...new Set(versions)].filter((v) => v && installedVersions.includes(v))
  const always = installed([current, waiting ?? previous]).length
  const ranked = installed([current, waiting, previous, ...[...installedVersions].sort(compareCliVersions).reverse()])
  const keepers = new Set(ranked.slice(0, Math.max(retain, always)))

  return installedVersions.filter((v) => !keepers.has(v))
}

/**
 * Prune installed CLI versions according to the retention policy. Removes
 * `~/.ouro-cli/versions/{version}/` directories for versions outside the
 * retention window, Node's compile cache and the Desk copies no kept version runs. Best-effort: per-version delete failures are logged
 * via nerves but don't propagate.
 *
 * Called from the activate path (cli-defaults.ts) so that every successful
 * `ouro up` self-prunes. The user observed `~/.ouro-cli/versions/` going
 * back to alpha.85 from March 20 — every CLI version they'd ever installed
 * was still on disk because nothing ever GCed.
 */
export function pruneOldVersions(
  retain: number = DEFAULT_RETAIN_VERSIONS,
  deps: Pick<OuroVersionManagerDeps, "homeDir" | "readdirSync" | "readlinkSync" | "rmSync"> & { waiting?: string; preserve?: string[]; releasePrevious?: boolean } = {},
): { kept: string[]; deleted: string[]; failed: Array<{ version: string; error: string }> } {
  const cliHome = getOuroCliHome(deps.homeDir)
  /* v8 ignore start -- dep defaults: tests always inject @preserve */
  const readdirSync = deps.readdirSync ?? ((p: string, opts: { withFileTypes: true }) => fs.readdirSync(p, opts))
  const readlinkSync = deps.readlinkSync ?? fs.readlinkSync
  const rmSync = deps.rmSync ?? fs.rmSync
  /* v8 ignore stop */

  const versionsDir = path.join(cliHome, "versions")
  let installed: string[]
  try {
    installed = readdirSync(versionsDir, { withFileTypes: true })
      .filter((e) => e.isDirectory())
      .map((e) => e.name)
  } catch {
    return { kept: [], deleted: [], failed: [] }
  }

  const current = (() => {
    try { return path.basename(readlinkSync(path.join(cliHome, "CurrentVersion"))) } catch { return null }
  })()
  const previous = (() => {
    // Without an installed current version, the previous one may be the only way back.
    if (deps.releasePrevious && current && installed.includes(current)) return null
    try { return path.basename(readlinkSync(path.join(cliHome, "previous"))) } catch { return null }
  })()

  const toDelete = selectVersionsToPrune(installed, { current, previous, waiting: deps.waiting }, retain)
  const deleted: string[] = []
  const failed: Array<{ version: string; error: string }> = []

  for (const version of toDelete) {
    // During drift the live daemon and the recorded launch target can both differ from CurrentVersion.
    if (deps.preserve?.includes(version)) continue
    const versionDir = path.join(versionsDir, version)
    try {
      rmSync(versionDir, { recursive: true, force: true })
      deleted.push(version)
    } catch (error) {
      failed.push({
        version,
        error: error instanceof Error ? error.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(error),
      })
    }
  }

  // Node files compiled code by script path, which holds the version, and never removes it (compile-cache.ts). The next
  // command rebuilds what it needs. A command writing there now can make this fail; the next prune gets it.
  if (deleted.length > 0) {
    try { rmSync(path.join(cliHome, "cache", "node-compile"), { recursive: true, force: true }) } catch { /* next prune */ }
    for (const folder of chosenCompileCache(readdirSync)) {
      try { rmSync(folder, { recursive: true, force: true }) } catch { /* next prune */ }
    }
  }

  const kept = installed.filter((v) => !deleted.includes(v))
  pruneDeskCopies(kept.map((v) => path.join(versionsDir, v)), path.dirname(cliHome), { readdirSync, rmSync })

  emitNervesEvent({
    component: "daemon",
    event: "daemon.cli_versions_pruned",
    message: `pruned ${deleted.length} old CLI versions`,
    meta: { retain, deleted, failed: failed.length, kept },
  })

  return { kept, deleted, failed }
}

/**
 * NODE_COMPILE_CACHE can name any folder, so only what Node made there goes: a folder named for a Node build, holding
 * nothing but cached code.
 */
function chosenCompileCache(readdirSync: NonNullable<OuroVersionManagerDeps["readdirSync"]>): string[] {
  const chosen = process.env.NODE_COMPILE_CACHE
  if (!chosen) return []
  const list = (dir: string) => {
    try { return readdirSync(dir, { withFileTypes: true }) } catch { return null } // Nothing cached yet, or unreadable.
  }
  return (list(chosen) ?? [])
    .filter((entry) => entry.isDirectory() && NODE_CACHE_FOLDER.test(entry.name))
    .map((entry) => path.join(chosen, entry.name))
    .filter((folder) => list(folder)?.every((file) => file.isFile() && NODE_CACHE_FILE.test(file.name)))
}
const NODE_CACHE_FOLDER = /^v\d+\.\d+\.\d+(-[\w.]+)?-(arm|arm64|ia32|loong64|mips|mipsel|ppc|ppc64|riscv64|s390x|x64)-[0-9a-f]{8}(-\d+)?$/
/** Some Node versions add `.cache`, and one being written ends in six random characters. */
const NODE_CACHE_FILE = /^[0-9a-f]{8}(\.cache)?(\.\w{6})?$/

/**
 * Removes the Desk copies in `~/.cache/ouroboros/desk` that no kept version runs. Each version runs Desk from a copy named
 * by the tree its stamp records (`runnableDeskDir`, desk-mcp.ts), and nothing else removes one. If a kept version's stamp
 * can't be read, every copy stays. A source checkout that finds its copy gone fetches it again (scripts/desk-vendor.cjs).
 */
function pruneDeskCopies(keptVersionDirs: string[], home: string, deps: Required<Pick<OuroVersionManagerDeps, "readdirSync" | "rmSync">>): void {
  try {
    for (const copy of unusedDeskCopies(keptVersionDirs, home, deps.readdirSync)) deps.rmSync(copy, { recursive: true, force: true })
  } catch { /* A copy that would not go: the next prune looks again. */ }
}

function unusedDeskCopies(keptVersionDirs: string[], home: string, readdirSync: NonNullable<OuroVersionManagerDeps["readdirSync"]>): string[] {
  const copies = path.join(home, ".cache", "ouroboros", "desk")
  try {
    const inUse = keptVersionDirs.map((dir) => JSON.parse(fs.readFileSync(path.join(dir, "node_modules", "@ouro.bot", "cli", "vendor", "desk", ".ouro-desk.json"), "utf8")).tree)
    if (!inUse.every((tree) => DESK_TREE.test(tree))) return []
    return readdirSync(copies, { withFileTypes: true }).filter(({ name }) => DESK_TREE.test(name) && !inUse.includes(name)).map(({ name }) => path.join(copies, name))
  } catch {
    return [] // No copies yet, or an unread stamp.
  }
}

/**
 * The disk that `pruneOldVersions` would free by removing the previous version too, in bytes: its folder, the compile
 * caches on the same disk and the Desk copies only it runs. Versions share dependencies by hard link, and a shared file frees nothing
 * until its last link goes, so a file counts only when every link to it goes.
 */
export function bytesFreedWithoutPrevious(homeDir: string, preserve: string[]): number {
  const cliHome = getOuroCliHome(homeDir)
  const previous = getPreviousVersion({ homeDir })
  const current = getCurrentVersion({ homeDir })
  const installed = listInstalledVersions({ homeDir })
  if (!previous || previous === current || preserve.includes(previous) || !installed.includes(previous)) return 0
  const versionDir = (version: string) => path.join(cliHome, "versions", version)
  const disk = fs.statSync(versionDir(previous)).dev
  const pending = [
    versionDir(previous),
    ...chosenCompileCache((dir, options) => fs.readdirSync(dir, options)),
    path.join(cliHome, "cache", "node-compile"),
    ...unusedDeskCopies(installed.filter((version) => version !== previous).map(versionDir), path.dirname(cliHome), (dir, options) => fs.readdirSync(dir, options)),
  ]
  const linksSeen = new Map<number, number>()
  let bytes = 0
  while (pending.length > 0) {
    const file = pending.pop()!
    const stat = fs.lstatSync(file, { throwIfNoEntry: false })
    if (!stat || stat.dev !== disk) continue
    if (stat.isDirectory()) {
      try {
        pending.push(...fs.readdirSync(file).map((name) => path.join(file, name)))
      } catch { /* Gone since, or unreadable: count what can be read. */ }
    } else {
      const seen = (linksSeen.get(stat.ino) ?? 0) + 1
      linksSeen.set(stat.ino, seen)
      if (seen !== stat.nlink) continue
    }
    bytes += stat.blocks * 512
  }
  return bytes
}
const DESK_TREE = /^[0-9a-f]{40}$/

export function ensureLayout(deps: Pick<OuroVersionManagerDeps, "homeDir" | "mkdirSync">): void {
  const cliHome = getOuroCliHome(deps.homeDir)
  /* v8 ignore next -- dep default: tests always inject @preserve */
  const mkdirSync = deps.mkdirSync ?? fs.mkdirSync

  mkdirSync(cliHome, { recursive: true })
  mkdirSync(path.join(cliHome, "bin"), { recursive: true })
  mkdirSync(path.join(cliHome, "versions"), { recursive: true })

  emitNervesEvent({
    component: "daemon",
    event: "daemon.cli_layout_ensured",
    message: "CLI directory layout ensured",
    meta: { cliHome },
  })
}
