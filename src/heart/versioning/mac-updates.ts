import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { agentsOnV2OnlyMachine } from "../daemon/v2-daemon"
import { UPDATER_PLIST_LABEL } from "./updater-launchd"

/**
 * What keeps `ouro` up to date on a Mac by itself:
 * - `ouro-v2`: every agent here runs on ouro-v2, whose hourly update job updates `ouro` too
 *   (engine/crates/ouro-cli/src/ouro_update.rs), so v1's job is not installed. `works` once that job has done so lately;
 *   an ouro-v2 from before it could, or one that isn't running, doesn't;
 * - `updater`: v1's own hourly launchd job;
 * - `held`: every agent here runs on ouro-v2 and `heldBy` has `autoUpdate` off, which holds both
 *   programs, so an unattended pass from v1's job does nothing either;
 * - `nothing`: v1's job is missing.
 */
export type MacUpdates =
  | { by: "updater" | "nothing" }
  | { by: "ouro-v2"; works: boolean }
  | { by: "held"; heldBy: string }

// 48 h: this session for #3238 12-23, a guess, the same as STOPPED_AFTER_MS in ouro_update.rs so both programs agree.
const STOPPED_AFTER_MS = 48 * 60 * 60 * 1000

export function macUpdates(homeDir: string): MacUpdates {
  const updates = readMacUpdates(homeDir)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.mac_updates_checked",
    message: "checked what keeps ouro up to date on this Mac",
    meta: { ...updates },
  })
  return updates
}

function readMacUpdates(homeDir: string): MacUpdates {
  const bundlesRoot = path.join(homeDir, "AgentBundles")
  const agents = agentsOnV2OnlyMachine(bundlesRoot)
  const heldBy = agents.find((agent) => autoUpdateIsOff(path.join(bundlesRoot, `${agent}.ouro`)))
  if (heldBy !== undefined) return { by: "held", heldBy }
  const works = agents.length > 0 && ouroV2UpdatesOuro(homeDir)
  // ouro-v2 stands aside for v1's job while launchd has it, so a recent run says launchd doesn't.
  if (works) return { by: "ouro-v2", works }
  if (fs.existsSync(path.join(homeDir, "Library", "LaunchAgents", `${UPDATER_PLIST_LABEL}.plist`))) return { by: "updater" }
  return agents.length > 0 ? { by: "ouro-v2", works } : { by: "nothing" }
}

/** Whether ouro-v2's job has run `ouro`'s update pass lately. */
function ouroV2UpdatesOuro(homeDir: string): boolean {
  try {
    const last = JSON.parse(fs.readFileSync(path.join(homeDir, ".ouro-cli", "auto-update-ouro.json"), "utf-8")) as { at_ms: number }
    return Date.now() - last.at_ms < STOPPED_AFTER_MS
  } catch {
    return false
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
      return updates.works
        ? "unattended updates on this Mac: on (every agent here runs on ouro-v2, whose hourly update job updates `ouro` too; `ouro-v2 doctor` shows its last run)"
        : "unattended updates on this Mac: not seen working (every agent here runs on ouro-v2, whose hourly update job should update `ouro` too, but has no recent run; `ouro-v2 update` gets a build that does it, `ouro-v2 doctor` says what else is wrong, and `ouro self-update` updates `ouro` now)"
    case "held":
      return `unattended updates on this Mac: off (\`autoUpdate\` is off in ${updates.heldBy}'s agent.json, which holds \`ouro\` and ouro-v2)`
    case "nothing":
      return "unattended updates on this Mac: off (turn on with `ouro self-update`, which installs the hourly launchd job)"
  }
}
