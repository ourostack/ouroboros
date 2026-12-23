import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { agentsOnV2OnlyMachine } from "../daemon/v2-daemon"
import { UPDATER_PLIST_LABEL } from "./updater-launchd"

/**
 * What keeps `ouro` up to date on a Mac by itself:
 * - `updater`: v1's own hourly launchd job;
 * - `ouro-v2`: every agent here runs on ouro-v2, whose hourly update job updates `ouro` too
 *   (engine/crates/ouro-cli/src/ouro_update.rs), so v1's job is not installed;
 * - `held`: every agent here runs on ouro-v2 and `heldBy` has `autoUpdate` off, which holds both
 *   programs, so an unattended pass from v1's job does nothing either;
 * - `nothing`: v1's job is missing.
 */
export type MacUpdates =
  | { by: "updater" | "ouro-v2" | "nothing" }
  | { by: "held"; heldBy: string }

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
  if (fs.existsSync(path.join(homeDir, "Library", "LaunchAgents", `${UPDATER_PLIST_LABEL}.plist`))) return { by: "updater" }
  return { by: agents.length > 0 ? "ouro-v2" : "nothing" }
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
      return "unattended updates on this Mac: on (every agent here runs on ouro-v2, whose hourly update job updates `ouro` too; `ouro-v2 doctor` shows its last run)"
    case "held":
      return `unattended updates on this Mac: off (\`autoUpdate\` is off in ${updates.heldBy}'s agent.json, which holds \`ouro\` and ouro-v2)`
    case "nothing":
      return "unattended updates on this Mac: off (turn on with `ouro self-update`, which installs the hourly launchd job)"
  }
}
