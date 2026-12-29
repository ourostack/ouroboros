import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { agentsOnV2OnlyMachine } from "../daemon/v2-daemon"
import { UPDATER_PLIST_LABEL } from "./updater-launchd"

/**
 * What keeps `ouro` up to date on a Mac by itself:
 * - `ouro-v2`: no agent here uses v1's daemon, and ouro-v2's hourly update job updates `ouro` too
 *   (engine/crates/ouro-cli/src/ouro_update.rs), so v1's job is not installed. It doesn't work while that job has no
 *   recent run (an ouro-v2 from before it could, or one that isn't running) or while its last run failed: `lastRun`;
 * - `updater`: v1's own hourly launchd job;
 * - `held`: no agent here uses v1's daemon and `heldBy` has `autoUpdate` off, which holds both
 *   programs, so an unattended pass from v1's job does nothing either;
 * - `nothing`: v1's job is missing.
 *
 * `v1JobLoaded` asks launchd, as ouro-v2 does, since v1's job can be on disk and no longer loaded.
 */
export type MacUpdates =
  | { by: "updater" | "nothing" }
  | { by: "ouro-v2"; works: boolean; lastRun?: string }
  | { by: "held"; heldBy: string }

// 4 days: this session for #3238 12-23, a guess, the same as STOPPED_AFTER_MS in ouro_update.rs so both programs agree.
const STOPPED_AFTER_MS = 4 * 24 * 60 * 60 * 1000

// 3 passes: this session for #4732 12-28, match doctor's combined slow streak; derived from TRANSIENT_IS_RED in ouro_update.rs.
const TRANSIENT_IS_RED = 3

export function macUpdates(homeDir: string, v1JobLoaded: () => boolean): MacUpdates {
  const updates = readMacUpdates(homeDir, v1JobLoaded)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.mac_updates_checked",
    message: "checked what keeps ouro up to date on this Mac",
    meta: { ...updates },
  })
  return updates
}

function readMacUpdates(homeDir: string, v1JobLoaded: () => boolean): MacUpdates {
  const bundlesRoot = path.join(homeDir, "AgentBundles")
  const agents = agentsOnV2OnlyMachine(bundlesRoot)
  const heldBy = agents.find((agent) => autoUpdateIsOff(path.join(bundlesRoot, `${agent}.ouro`)))
  if (heldBy !== undefined) return { by: "held", heldBy }
  const v1JobWritten = fs.existsSync(path.join(homeDir, "Library", "LaunchAgents", `${UPDATER_PLIST_LABEL}.plist`))
  if (agents.length === 0) return { by: v1JobWritten ? "updater" : "nothing" }
  // ouro-v2 stands aside for v1's job while launchd has it.
  if (v1JobLoaded()) return { by: "updater" }
  return { by: "ouro-v2", ...ouroV2LastRun(homeDir) }
}

/** What ouro-v2's job last did for `ouro`, by the rule of ouro-v2's doctor (`says` in ouro_update.rs). */
function ouroV2LastRun(homeDir: string): { works: boolean; lastRun?: string } {
  try {
    const file = path.join(homeDir, ".ouro-cli", "auto-update-ouro.json")
    const last = JSON.parse(fs.readFileSync(file, "utf-8")) as { at_ms: number; ok: boolean; says: string; unreachable: number; check_timeouts?: number; install_timeouts?: number; held?: string | null }
    if (!(Date.now() - last.at_ms < STOPPED_AFTER_MS)) return { works: false }
    // New jobs write the combined streak under the oldest key, `unreachable`.
    const streak = Math.max(last.unreachable, last.check_timeouts ?? 0, last.install_timeouts ?? 0)
    return (last.ok && !last.held) || (streak > 0 && streak < TRANSIENT_IS_RED) ? { works: true } : { works: false, lastRun: last.says }
  } catch {
    return { works: false }
  }
}

/** Off when it can't be read, as in ouro-v2. */
function autoUpdateIsOff(bundleRoot: string): boolean {
  try {
    const config = JSON.parse(fs.readFileSync(path.join(bundleRoot, "agent.json"), "utf-8")) as { autoUpdate?: unknown }
    return config.autoUpdate !== undefined && config.autoUpdate !== true
  } catch {
    return true
  }
}

/** The answer of `ouro self-update status` on a Mac. */
export function renderMacUpdates(updates: MacUpdates): string {
  switch (updates.by) {
    case "updater":
      return `unattended updates on this Mac: on (the ${UPDATER_PLIST_LABEL} launchd job checks hourly)`
    case "ouro-v2":
      if (updates.lastRun !== undefined) {
        return `unattended updates on this Mac: not working (ouro-v2's hourly update job updates \`ouro\` here; its last run said: ${updates.lastRun}; \`ouro-v2 doctor\` says what to do)`
      }
      return updates.works
        ? "unattended updates on this Mac: on (no agent here uses v1's daemon, and ouro-v2's hourly update job updates `ouro` too; `ouro-v2 doctor` shows its last run)"
        : "unattended updates on this Mac: not seen working (no agent here uses v1's daemon, and ouro-v2's hourly update job should update `ouro` too, but has no recent run; `ouro update` updates both now, and `ouro-v2 doctor` says what else is wrong)"
    case "held":
      return `unattended updates on this Mac: off (\`autoUpdate\` is off in ${updates.heldBy}'s agent.json, which holds \`ouro\` and ouro-v2)`
    case "nothing":
      return "unattended updates on this Mac: off (turn on with `ouro update`, which installs the hourly launchd job)"
  }
}
