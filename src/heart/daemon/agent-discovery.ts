import * as fs from "fs"
import * as path from "path"
import { execFileSync as nodeExecFileSync } from "child_process"
import { getAgentBundlesRoot } from "../identity"
import { readMachineIdentity } from "../machine-identity"
import { emitNervesEvent } from "../../nerves/runtime"
import { readBundleSyncHealth, type BundleSyncFailure, type BundleSyncSkippedFile } from "../sync-health"
import { parsePresenceBlock, readLocalPresenceSettings, type PresenceBlock } from "./presence"
import { readJsonObject, runsOnOuroV2 } from "./v2-bundle"

type Readdir = (target: string, options: { withFileTypes: true }) => fs.Dirent[]
type ReadText = (target: string, encoding: "utf-8") => string
type GitExec = (command: string, args: string[], options: { cwd: string; stdio: "pipe"; timeout: number }) => Buffer
type ExistsSync = (target: string) => boolean

export interface AgentDiscoveryOptions {
  bundlesRoot?: string
  readdirSync?: Readdir
  readFileSync?: ReadText
  execFileSync?: GitExec
  existsSync?: ExistsSync
  /**
   * This machine's stable id (`~/.ouro-cli/machine.json`). Undefined reads it
   * from disk without creating it; null means this machine has no identity
   * yet, so no agent is homed here.
   */
  machineId?: string | null
  /**
   * This machine's hostname aliases, used to spot a home that names this
   * machine's hostname under a different id (a replaced machine.json).
   * Read from disk together with `machineId` when that is undefined.
   */
  hostnameAliases?: readonly string[]
  /**
   * Whether this machine follows `presence` rosters (`~/.ouro-cli/presence.json`).
   * Undefined reads the local setting.
   */
  presenceEnabled?: boolean
}

/**
 * The home-machine lease in a bundle's synced agent.json: the one machine that
 * runs the agent. `ouro move <agent> here` writes it.
 */
export interface AgentHome {
  machineId: string
  machineName: string
  since: string
  previous?: { machineId: string; machineName: string }
}

/**
 * Where an agent runs, seen from this machine:
 * - `here`: homed on this machine; the daemon runs it.
 * - `elsewhere`: homed on another machine; the daemon never runs it here.
 * - `unclaimed`: no home, and this machine already holds a home for some
 *   agent, so it runs only its own agents and leaves this one alone.
 * - `fallback`: no home, and this machine holds no home at all. The daemon
 *   keeps running it as before leases existed, so an upgrade never takes an
 *   agent dark. `ouro move <agent> here` turns it into a real home.
 */
export type AgentHomeState = "here" | "elsewhere" | "unclaimed" | "fallback"

export interface BundleAgentRow {
  name: string
  enabled: boolean
  /**
   * Optional bundle classification. Currently only `"library"` is recognized
   * (e.g. SerpentGuide.ouro, RepairGuide.ouro — content-only bundles that ship
   * as part of the harness, are never spawned as agents, and are excluded
   * from sync rows). When the field is absent or any value other than
   * `"library"`, the bundle is treated as a regular agent.
   */
  kind?: string
  /**
   * Present when agent.json says the bundle is enabled but the daemon refuses
   * to manage it because it still looks like an unadopted scaffold.
   */
  managementBlockedReason?: string
  /** Present for enabled, manageable, non-library bundles: where this agent runs. */
  homeState?: AgentHomeState
  /** The home machine's label (name plus a short id), when the agent has a home. */
  homeMachine?: string
  /**
   * True when the agent is homed elsewhere under a machine name that matches
   * this machine's hostname: likely this machine's own home under an id that
   * was since replaced, which would otherwise leave the agent dark silently.
   */
  homeNameMatchesThisMachine?: true
  /** True when the agent runs here because its presence roster names this machine. */
  presence?: true
}

interface DiscoveredBundleAgentRow extends BundleAgentRow {
  manageable: boolean
  home: AgentHome | null
  presenceBlock: PresenceBlock | null
}

export type PrivateRuntimeConfigSource = "default" | "privateRuntime" | "unreadable"

export interface PrivateRuntimeConfig {
  autoStart: boolean
  source: PrivateRuntimeConfigSource
  error?: string
}

/**
 * True when the value is the string `"library"`. Library bundles are
 * content-only resources — never run as agents, never appear in sync surfaces.
 */
export function isLibraryKind(kind: unknown): boolean {
  return kind === "library"
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value)
}

function hasConfiguredVault(parsed: Record<string, unknown>): boolean {
  const vault = parsed.vault
  if (!isRecord(vault)) return false
  return typeof vault.email === "string" && vault.email.trim().length > 0
    && typeof vault.serverUrl === "string" && vault.serverUrl.trim().length > 0
}

function hasEnabledSync(parsed: Record<string, unknown>): boolean {
  const sync = parsed.sync
  return isRecord(sync) && sync.enabled === true
}

function hasEnabledExternalSense(parsed: Record<string, unknown>): boolean {
  const senses = parsed.senses
  if (!isRecord(senses)) return false
  for (const [name, value] of Object.entries(senses)) {
    if (name === "cli") continue
    if (isRecord(value) && value.enabled === true) return true
  }
  return false
}

function isManageableAgentConfig(parsed: Record<string, unknown>): boolean {
  return hasConfiguredVault(parsed)
    || hasEnabledSync(parsed)
    || hasEnabledExternalSense(parsed)
}

function nonEmptyString(value: unknown): string | null {
  return typeof value === "string" && value.trim().length > 0 ? value.trim() : null
}

/** Parse the `home` block of agent.json; null when absent or unusable. */
export function parseAgentHome(value: unknown): AgentHome | null {
  if (!isRecord(value)) return null
  const machineId = nonEmptyString(value.machineId)
  if (!machineId) return null
  const home: AgentHome = {
    machineId,
    machineName: nonEmptyString(value.machineName) ?? machineId,
    since: nonEmptyString(value.since) ?? "",
  }
  const previous = isRecord(value.previous) ? parseAgentHome(value.previous) : null
  if (previous) home.previous = { machineId: previous.machineId, machineName: previous.machineName }
  return home
}

/** Hostnames compare without case or a trailing `.local`. */
export function normalizeMachineName(name: string): string {
  return name.trim().replace(/\.local$/i, "").toLowerCase()
}

/**
 * How a home is shown: its name plus a short id, so two Macs that are both
 * called "Mac" stay distinguishable.
 */
export function agentHomeLabel(home: { machineId: string; machineName: string }): string {
  if (home.machineName === home.machineId) return home.machineId
  return `${home.machineName} (${home.machineId.replace(/^machine_/, "").slice(0, 8)})`
}

/**
 * The home this bundle names when it is another machine, else null. Used by
 * the turn pipeline to decline turns for an agent that has moved away.
 */
export function readAgentHomeElsewhere(
  agentRoot: string,
  machineId: string | null = readMachineIdentity()?.machineId ?? null,
  presenceEnabled?: boolean,
): AgentHome | null {
  if (machineId === null) return null
  let home: AgentHome | null
  try {
    const parsed = JSON.parse(fs.readFileSync(path.join(agentRoot, "agent.json"), "utf-8")) as { home?: unknown; presence?: unknown }
    const roster = parsePresenceBlock(parsed.presence)
    if (roster?.machines.some((machine) => machine.machineId === machineId) && (presenceEnabled ?? readLocalPresenceSettings().enabled)) return null
    home = parseAgentHome(parsed.home)
  } catch {
    return null
  }
  return home && home.machineId !== machineId ? home : null
}

/** Another machine v1 may run this agent on: its home, or one it is present on. Null when there is none. */
export function otherV1Machine(agentRoot: string, machineId: string | null = readMachineIdentity()?.machineId ?? null): { name: string; present: boolean } | null {
  const config = readJsonObject(path.join(agentRoot, "agent.json"))
  const other = parsePresenceBlock(config.presence)?.machines.find((machine) => machine.machineId !== machineId)
  if (other) return { name: other.name, present: true }
  const home = parseAgentHome(config.home)
  return home && home.machineId !== machineId ? { name: agentHomeLabel(home), present: false } : null
}

function stripDiscoveryMetadata(row: DiscoveredBundleAgentRow): BundleAgentRow {
  const publicRow: BundleAgentRow = { name: row.name, enabled: row.enabled }
  if (row.kind !== undefined) publicRow.kind = row.kind
  if (row.managementBlockedReason !== undefined) {
    publicRow.managementBlockedReason = row.managementBlockedReason
  }
  if (row.homeState !== undefined) publicRow.homeState = row.homeState
  if (row.home) publicRow.homeMachine = agentHomeLabel(row.home)
  if (row.homeNameMatchesThisMachine) publicRow.homeNameMatchesThisMachine = true
  if (row.presence) publicRow.presence = true
  return publicRow
}

/**
 * Walk the bundles root and return one row per `<name>.ouro` directory whose
 * `agent.json` is readable and parseable. Includes both enabled and disabled
 * agents AND library-kind bundles — callers that need only real agents should
 * use `listEnabledBundleAgents` (which filters both `enabled` and `kind`).
 *
 * Bundles whose `agent.json` is missing, malformed, or unreadable are skipped
 * silently (they aren't real agents from the harness's perspective).
 *
 * Sorted alphabetically by name for stable display.
 */
function discoverBundleAgents(options: AgentDiscoveryOptions = {}): DiscoveredBundleAgentRow[] {
  const bundlesRoot = options.bundlesRoot ?? getAgentBundlesRoot()
  const readdirSync = options.readdirSync ?? fs.readdirSync
  const readFileSync = options.readFileSync ?? fs.readFileSync

  let entries: fs.Dirent[]
  try {
    entries = readdirSync(bundlesRoot, { withFileTypes: true })
  } catch {
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.agent_discovery_failed",
      message: "failed to read bundle root for daemon agent discovery",
      meta: { bundlesRoot },
    })
    return []
  }

  const discovered: DiscoveredBundleAgentRow[] = []
  for (const entry of entries) {
    if (!entry.isDirectory() || !entry.name.endsWith(".ouro")) continue
    const agentName = entry.name.slice(0, -5)
    const configPath = path.join(bundlesRoot, entry.name, "agent.json")
    let enabled = true
    let kind: string | undefined
    let manageable = false
    let home: AgentHome | null = null
    let presenceBlock: PresenceBlock | null = null
    try {
      const raw = readFileSync(configPath, "utf-8")
      const parsed = JSON.parse(raw) as unknown
      if (!isRecord(parsed)) continue
      if (typeof parsed.enabled === "boolean") {
        enabled = parsed.enabled
      }
      if (typeof parsed.kind === "string") {
        kind = parsed.kind
      }
      manageable = isManageableAgentConfig(parsed)
      home = parseAgentHome(parsed.home)
      presenceBlock = parsePresenceBlock(parsed.presence)
    } catch {
      continue
    }
    const row: DiscoveredBundleAgentRow = { name: agentName, enabled, manageable, home, presenceBlock }
    if (kind !== undefined) row.kind = kind
    if (enabled && !isLibraryKind(kind) && !manageable) {
      row.managementBlockedReason = "inactive scaffold: no vault locator, sync, or enabled external sense"
    }
    discovered.push(row)
  }

  if (discovered.length === 0) return discovered
  const identity = options.machineId === undefined ? readMachineIdentity() : null
  const machineId = options.machineId === undefined ? identity?.machineId ?? null : options.machineId
  const thisMachineNames = new Set((options.hostnameAliases ?? identity?.hostnameAliases ?? []).map(normalizeMachineName))
  const anyRoster = discovered.some((row) => row.presenceBlock !== null)
  const presenceEnabled = anyRoster && (options.presenceEnabled ?? readLocalPresenceSettings().enabled)
  const presentHere = (row: DiscoveredBundleAgentRow): boolean =>
    presenceEnabled && machineId !== null && !!row.presenceBlock?.machines.some((machine) => machine.machineId === machineId)
  const holdsAHome = machineId !== null && discovered.some((row) => row.home?.machineId === machineId || presentHere(row))
  for (const row of discovered) {
    if (!row.enabled || isLibraryKind(row.kind) || !row.manageable) continue
    if (presentHere(row)) {
      // Presence: every roster machine runs the agent; `home` stays for daemons that know only it.
      row.homeState = "here"
      row.presence = true
    } else if (row.home) {
      row.homeState = row.home.machineId === machineId ? "here" : "elsewhere"
      if (row.homeState === "elsewhere" && thisMachineNames.has(normalizeMachineName(row.home.machineName))) {
        row.homeNameMatchesThisMachine = true
      }
    } else {
      row.homeState = holdsAHome ? "unclaimed" : "fallback"
    }
  }

  return discovered.sort((left, right) => left.name.localeCompare(right.name))
}

export function listAllBundleAgents(options: AgentDiscoveryOptions = {}): BundleAgentRow[] {
  return discoverBundleAgents(options).map(stripDiscoveryMetadata)
}

/**
 * Real agents only — excludes both disabled bundles and library-kind bundles.
 * Library bundles (SerpentGuide, RepairGuide, …) are content-only and must
 * never appear in spawn lists, status rollups, or sync rows.
 */
export function listEnabledBundleAgents(options: AgentDiscoveryOptions = {}): string[] {
  return discoverBundleAgents(options)
    .filter((row) => row.enabled && !isLibraryKind(row.kind) && row.manageable)
    .map((row) => row.name)
}

/**
 * The agents this machine's daemon runs: enabled, manageable agents homed here,
 * plus unclaimed agents while this machine holds no home (`fallback`). Never one
 * that ouro-v2 runs: both would answer the same people.
 */
export function listHomeBundleAgents(options: AgentDiscoveryOptions = {}): string[] {
  return discoverBundleAgents(options)
    .filter((row) => row.enabled && !isLibraryKind(row.kind) && row.manageable)
    .filter((row) => row.homeState === "here" || row.homeState === "fallback")
    .filter((row) => !runsOnOuroV2(path.join(options.bundlesRoot ?? getAgentBundlesRoot(), `${row.name}.ouro`)))
    .map((row) => row.name)
}

export function readPrivateRuntimeConfig(agent: string, options: AgentDiscoveryOptions = {}): PrivateRuntimeConfig {
  const bundlesRoot = options.bundlesRoot ?? getAgentBundlesRoot()
  const readFileSync = options.readFileSync ?? fs.readFileSync
  const configPath = path.join(bundlesRoot, `${agent}.ouro`, "agent.json")

  try {
    const raw = readFileSync(configPath, "utf-8")
    const parsed = JSON.parse(raw) as { privateRuntime?: unknown }
    const privateRuntime = parsed.privateRuntime
    if (privateRuntime && typeof privateRuntime === "object" && !Array.isArray(privateRuntime)) {
      return {
        autoStart: (privateRuntime as { autoStart?: unknown }).autoStart === true,
        source: "privateRuntime",
      }
    }
    return { autoStart: false, source: "default" }
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error)
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.private_runtime_policy_read_failed",
      message: "failed to read private-runtime auto-start policy; refusing autonomous private-runtime start",
      meta: {
        agent,
        configPath,
        error: message,
      },
    })
    return { autoStart: false, source: "unreadable", error: message }
  }
}

export interface BundleSyncRow {
  agent: string
  enabled: boolean
  remote: string
  /** The remote branch sync names explicitly; `sync.branch`, default "main" (as `SyncConfig`). */
  branch: string
  /** Resolved URL of the configured remote, when one exists. Undefined when sync is
   * disabled, the bundle isn't a git repo, or the bundle has no git remote
   * configured (local-only mode). */
  remoteUrl?: string
  /** True when the bundle directory contains a .git entry. Only meaningful
   * when `enabled` is true — a bundle with sync disabled doesn't need to be a
   * git repo. When sync is enabled and `gitInitialized` is false, the status
   * renderer shows an actionable "not a git repo" error and the agent sees
   * the same error surfaced as a syncFailure in its start-of-turn packet. */
  gitInitialized?: boolean
  /** Present while the bundle's last sync failed and none has succeeded since. */
  failure?: BundleSyncFailure
  /** Files sync left uncommitted because they are over the size limit. */
  skippedFiles?: BundleSyncSkippedFile[]
}

/**
 * Read the per-agent sync block from each enabled bundle's agent.json.
 * Used by the daemon (and stopped-state status renderer) to build per-agent
 * sync rows without depending on argv-derived global identity. Bundles that
 * cannot be read are skipped silently.
 *
 * For rows with sync enabled, also checks whether the bundle is a git repo
 * (via .git directory presence) and resolves the remote URL via
 * `git remote get-url <remote>`. On any error the URL is left undefined and
 * the status renderer falls back to "local only" or "not a git repo".
 */
export function listBundleSyncRows(options: AgentDiscoveryOptions = {}): BundleSyncRow[] {
  const bundlesRoot = options.bundlesRoot ?? getAgentBundlesRoot()
  const readFileSync = options.readFileSync ?? fs.readFileSync
  const execFileSync = options.execFileSync ?? nodeExecFileSync
  const existsSync = options.existsSync ?? fs.existsSync
  const agents = listEnabledBundleAgents(options)

  const rows: BundleSyncRow[] = []
  for (const agent of agents) {
    const bundleRoot = path.join(bundlesRoot, `${agent}.ouro`)
    const configPath = path.join(bundleRoot, "agent.json")
    let enabled = false
    let remote = "origin"
    let branch = "main"
    try {
      const raw = readFileSync(configPath, "utf-8")
      const parsed = JSON.parse(raw) as { sync?: { enabled?: unknown; remote?: unknown; branch?: unknown } }
      if (parsed.sync && typeof parsed.sync === "object") {
        if (typeof parsed.sync.enabled === "boolean") enabled = parsed.sync.enabled
        if (typeof parsed.sync.remote === "string" && parsed.sync.remote.length > 0) {
          remote = parsed.sync.remote
        }
        if (typeof parsed.sync.branch === "string" && parsed.sync.branch.length > 0) {
          branch = parsed.sync.branch
        }
      }
    } catch {
      // Best-effort: bundle without readable config still gets a row with defaults
    }

    const row: BundleSyncRow = { agent, enabled, remote, branch }

    if (enabled) {
      // Only meaningful when sync is enabled — we don't care about disabled bundles'
      // git state. Check .git presence before attempting any git invocation.
      const gitInitialized = existsSync(path.join(bundleRoot, ".git"))
      row.gitInitialized = gitInitialized

      if (gitInitialized) {
        try {
          const out = execFileSync("git", ["remote", "get-url", remote], {
            cwd: bundleRoot,
            stdio: "pipe",
            timeout: 5000,
          }).toString().trim()
          if (out.length > 0) row.remoteUrl = out
        } catch {
          // No remote configured or git missing — leave remoteUrl undefined.
        }
        const health = readBundleSyncHealth(bundleRoot, { readFileSync })
        if (health.failure) row.failure = health.failure
        if (health.skippedFiles.length > 0) row.skippedFiles = health.skippedFiles
      }
    }

    rows.push(row)
  }
  return rows
}
