/**
 * Type definitions for the `ouro doctor` system health check.
 *
 * Describes the structure of health check results: individual checks,
 * grouped categories, and the aggregated result.
 */

import type { RsvpCutoverDeps } from "../../rsvp/cutover"
import type { MacUpdates } from "../versioning/mac-updates"
import type { HostedMailIndexAuthorityObservation } from "../../mailroom/blob-store"

export type HostedMailAuthorityProbeResult =
  | { ok: true; observation: HostedMailIndexAuthorityObservation }
  | { ok: false; definitive: boolean; detail: string }

/** Result status for a single health check. */
export type DoctorCheckStatus = "pass" | "warn" | "fail"

/** A single health check result. */
export interface DoctorCheck {
  /** Stable machine-readable check identifier for automation and incident bundles. */
  id?: string
  /** Human-readable label for this check (e.g., "daemon socket exists"). */
  label: string
  /** Result status: pass, warn, or fail. */
  status: DoctorCheckStatus
  /** Optional detail message explaining the result. */
  detail?: string
}

/** A named group of related health checks. */
export interface DoctorCategory {
  /** Category name displayed as a section header (e.g., "Daemon"). */
  name: string
  /** Ordered list of checks within this category. */
  checks: DoctorCheck[]
}

/** Summary counts across all categories. */
export interface DoctorSummary {
  passed: number
  warnings: number
  failed: number
}

/** Aggregated result from a full doctor run. */
export interface DoctorResult {
  /** Ordered list of check categories. */
  categories: DoctorCategory[]
  /** Summary counts across all checks. */
  summary: DoctorSummary
}

/** Injectable dependencies for doctor checks. */
export interface DoctorDeps {
  /** Check whether a file/directory exists. */
  existsSync: (p: string) => boolean
  /** Read a file as UTF-8 string. */
  readFileSync: (p: string) => string
  /** Read directory entries. */
  readdirSync: (p: string) => string[]
  /** Get file stats (for permissions, size, and last-write freshness). */
  statSync: (p: string) => { mode: number; size: number; mtimeMs: number }
  /** Inspect a path without following symlinks when validating repair targets. */
  lstatSync?: (p: string) => { isDirectory: () => boolean; isFile?: () => boolean; isSymbolicLink: () => boolean }
  /** Resolve a canonical path when validating repair-target containment. */
  realpathSync?: (p: string) => string
  /** Check whether the daemon socket is alive. */
  checkSocketAlive: (socketPath: string) => Promise<boolean>
  /** Optional fetch implementation used for active network diagnostics. */
  fetchImpl?: typeof fetch
  /** Path to the daemon socket. */
  socketPath: string
  /** Root directory containing `<agent>.ouro` bundles (e.g., ~/AgentBundles). */
  bundlesRoot: string
  /** Optional machine-local daemon log directory (e.g., ~/.ouro-cli/daemon/logs). */
  daemonLogsDir?: string
  /** Home directory for the current user. */
  homedir: string
  /** Current PATH string used to resolve the `ouro` command. */
  envPath?: string
  /** Current Node platform. Used for platform-specific diagnostics. */
  platform: string
  /** Optional legacy RSVP root used for native live-send cutover preflight. */
  rsvpCutoverLegacyRoot?: string
  /** Optional injection for side-effect-free legacy RSVP cutover probes. */
  rsvpCutoverDeps?: RsvpCutoverDeps
  /**
   * The macOS account the daemon runs under, for the iMessage host check: read from its socket's owner, so it holds
   * even when `ouro doctor` runs as someone else. `user` is null when that account isn't this process's.
   */
  daemonAccount?: () => { running: boolean; user: string | null; uid: number }
  /** What keeps `ouro` up to date by itself on this Mac; null elsewhere. */
  macUpdates?: () => MacUpdates | null
  /** A macOS account's uid, or null when there is none; defaults to `id -u`. */
  accountUid?: (username: string) => number | null
  /** Optional mutation-free hosted index authority probe used by Mailroom diagnostics. */
  observeHostedMailAuthority?: (agentName: string) => Promise<HostedMailAuthorityProbeResult>
}
