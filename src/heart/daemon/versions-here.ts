// `ouro version` and `ouro rollback`: which builds of `ouro` and ouro-v2 this machine has, and the way back to an earlier
// one. Both read what each program keeps for itself, so they agree with `ouro update` and the hourly job.
import * as fs from "node:fs"
import * as path from "node:path"
import { emitNervesEvent } from "../../nerves/runtime"
import { getAgentBundlesRoot } from "../identity"
import { readMachineIdentity } from "../machine-identity"
import { syncNow } from "../sync"
import { pinHoldsUntil } from "../versioning/self-update"
import { readUpdateState } from "../versioning/update-state"
import type { VersionIntent } from "../versioning/version-intent"
import { listAllBundleAgents } from "./agent-discovery"
import { CLI_SYNC_LOCK_WAIT_MS, providerCliHomeDir, readAgentSyncConfigForCliMutation, v2Missing, writeVersionIntentWithRecoveryLauncher } from "./cli-exec"
import { formatVersionOutput } from "./cli-render"
import type { OuroCliCommand, OuroCliDeps } from "./cli-types"
import { compareVersions, leavePresence, PRESENCE_FIRST_VERSION } from "./presence"
import { runV2Command } from "./v2-daemon"
import { jsonData, v2AgentsHere, v2Runner } from "./v2-lifecycle"

type RollbackCommand = Extract<OuroCliCommand, { kind: "rollback" }>

interface Part {
  ok: boolean
  text: string
}

/** The installed ouro-v2: the build `ouro-v2 rollback` returns to is null when none is kept and undefined when this one is too old to say. */
interface V2Build {
  name: string
  earlier?: string | null
  heldUntil: number | null
  unreadable?: string
}

/** The installed ouro-v2, or null when there is none. */
async function v2Build(deps: OuroCliDeps): Promise<V2Build | null> {
  const answer = await v2Runner(deps)(["--version", "--json"])
  if (!answer) return null
  const data = jsonData(answer.stdout)
  if (!data) return { name: "unknown", heldUntil: null, unreadable: answer.stderr.trim() || "it gave no answer" }
  const hold = data.hold as { until: string } | null | undefined
  return {
    name: buildName(data),
    ...(data.previous === undefined ? {} : { earlier: data.previous && buildName(data.previous as Record<string, unknown>) }),
    heldUntil: hold ? Date.parse(hold.until) : null,
  }
}

function buildName({ version, commit }: Record<string, unknown>): string {
  const short = String(commit).slice(0, 9)
  return version ? `${version} (${short})` : short
}

function installedOuro(deps: OuroCliDeps): string | null {
  return deps.getCurrentCliVersion?.() ?? null
}

/** The version `ouro rollback` alone returns `ouro` to. */
function earlierOuro(deps: OuroCliDeps): string | null {
  const state = readUpdateState({ homeDir: deps.homeDir })
  // An update that failed its checks and was undone leaves itself as the previous version.
  return [deps.getPreviousCliVersion?.(), state?.removedPrevious]
    .find((version) => version && version !== installedOuro(deps) && !state?.failedVersions.includes(version)) ?? null
}

function reason(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function now(deps: OuroCliDeps): number {
  return (deps.now ?? Date.now)()
}

function stays(until: number): string {
  return `stays on this version until ${new Date(until).toISOString()}, then updates again; ouro update ends the wait now`
}

export async function showVersions(deps: OuroCliDeps): Promise<string> {
  const earlier = earlierOuro(deps)
  const kept = deps.listCliVersions?.()
  const download = earlier && kept && !kept.includes(earlier) ? ", which it downloads again: an update removed it to make room" : ""
  const others = (kept ?? []).filter((version) => version !== installedOuro(deps) && version !== earlier)
  const until = pinHoldsUntil(deps.readVersionIntent?.() ?? null, now(deps))
  const v2 = await v2Build(deps)
  const text = [
    `ouro ${installedOuro(deps) ?? formatVersionOutput()}`,
    `  ouro rollback returns to: ${earlier ? earlier + download : "nothing, no earlier version is kept"}`,
    ...(others.length > 0 ? [`  also kept here: ${others.join(", ")}`] : []),
    ...(until ? [`  ${stays(until)}`] : []),
    ...(v2 ? v2Lines(v2) : []),
  ].join("\n")
  emitNervesEvent({ component: "daemon", event: "daemon.versions_shown", message: "said which ouro and ouro-v2 are installed", meta: { ouroV2: v2 !== null } })
  deps.writeStdout(text)
  const [agent] = v2 ? [] : v2AgentsHere(deps)
  if (agent) throw v2Missing(`${agent.name} runs on ouro-v2`, "its version can't be read", "--version")
  return text
}

function v2Lines(v2: V2Build): string[] {
  if (v2.unreadable) return [`ouro-v2: couldn't read its version: ${v2.unreadable}`]
  const earlier = v2.earlier === undefined ? "nothing, this build is too old to go back by itself" : v2.earlier ?? "nothing, no earlier build is kept"
  return [`ouro-v2 ${v2.name}`, `  ouro rollback returns to: ${earlier}`, ...(v2.heldUntil ? [`  ${stays(v2.heldUntil)}`] : [])]
}

/** Takes back the program a version belongs to, or both programs when none is named. Neither one's failure stops or hides the other's. */
export async function rollBack(command: RollbackCommand, deps: OuroCliDeps): Promise<string> {
  const { version } = command
  emitNervesEvent({ component: "daemon", event: "daemon.rollback_start", message: "going back to an earlier version", meta: { version: version ?? null } })
  const texts: string[] = []
  const say = ({ ok, text }: Part): void => {
    deps.writeStdout(text)
    texts.push(text)
    if (!ok) deps.setExitCode?.(1)
  }
  const forV2 = version?.startsWith("v2-") === true
  const v2 = version ? null : await v2Build(deps)
  const target = forV2 ? null : version ?? earlierOuro(deps)
  let ouro: Part | null = null
  if (target) {
    try {
      ouro = await ouroBackTo(target, command.force === true, deps)
    } catch (error) {
      ouro = { ok: false, text: `ouro: not rolled back: ${reason(error)}` }
    }
    // A second plain `ouro rollback` returns each program to where it was, so a retry names the one that failed.
    if (!ouro.ok && v2?.earlier) ouro.text += `\nTo try ouro again, run ouro rollback ${target}. A plain ouro rollback would act on ouro-v2 too.`
    say(ouro)
  } else if (!forV2) {
    say({ ok: Boolean(v2?.earlier), text: "ouro: no previous version is kept here, so it stays as it is. To go back to a release, name it: ouro rollback <version>" })
  }

  // ouro-v2 goes last: going back restarts the agents, and one of them may be what runs this.
  let missing: Error | null = null
  if (forV2 || v2?.earlier) {
    const args = version ? ["update", "--version", version] : ["rollback"]
    /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
    const exitCode = await (deps.runV2Command ?? runV2Command)(args[0], args)
    if (exitCode === null) missing = v2Missing(`${args.at(-1)} needs ouro-v2`, "ouro-v2 wasn't rolled back", args.join(" "))
    else if (exitCode !== 0) {
      // One made from source has no release to name.
      const release = /^v2-\S+/.exec(v2?.earlier ?? "")?.[0]
      if (target) say({ ok: false, text: `ouro-v2: not rolled back. To try it again, run ${release ? `ouro rollback ${release}` : "ouro-v2 rollback"}. A plain ouro rollback would act on ouro too.` })
      deps.setExitCode?.(exitCode)
    }
  } else if (v2) {
    const why = v2.unreadable ? `couldn't read its version (${v2.unreadable})` : v2.earlier === null ? "no earlier build is kept here" : "this build is too old to go back by itself"
    say({ ok: !v2.unreadable && target !== null, text: `ouro-v2: ${why}, so it stays as it is. To go back to a release, name it: ouro rollback v2-<release>` })
  } else if (!version) {
    const [agent] = v2AgentsHere(deps)
    if (agent) {
      say({ ok: false, text: `ouro-v2: not rolled back: ${agent.name} runs on ouro-v2, and it isn't on this terminal's PATH or in ~/.local/bin.\nIf it is installed somewhere else, run it from there: <path to ouro-v2> rollback\nIf it isn't installed, install the release you want: https://github.com/ourostack/ouroboros/blob/main/engine/README.md#install-a-shared-binary` })
    }
  }
  // Stopping v1's daemon stops its agents, and one of them may be what runs this, so everything else is done and said by now.
  if (ouro?.ok) {
    try {
      await deps.sendCommand(deps.socketPath, { kind: "daemon.stop" })
    } catch {
      // The daemon may not be running, and there may be none here.
    }
  }
  emitNervesEvent({ component: "daemon", event: "daemon.rollback_end", message: "went back to an earlier version", meta: { version: version ?? null } })
  if (missing) throw missing
  return texts.join("\n")
}

async function ouroBackTo(target: string, force: boolean, deps: OuroCliDeps): Promise<Part> {
  const refused = (text: string): Part => ({ ok: false, text: `ouro: ${text}` })
  // The previous version can be gone too: an update that waits for its switch takes its place on a small disk.
  if (deps.listCliVersions && !deps.listCliVersions().includes(target)) {
    try {
      await deps.installCliVersion!(target)
    } catch (error) {
      return refused(`not rolled back: failed to install version ${target}: ${reason(error)}`)
    }
  }
  const validation = deps.validateCliVersionForActivation?.(target)
  if (validation && !validation.ok) return refused(`refusing to roll back to ${target}: ${validation.message}`)

  const { left, unpublished } = await leaveRosters(target, deps)
  if (unpublished.length > 0 && !force) {
    return refused(`could not publish that this machine left ${unpublished.join(", ")}'s presence roster, so ouro wasn't rolled back: a daemon on ${target} would run their shared senses while a peer still does; fix bundle sync (\`ouro sync --agent <agent>\`), or run \`ouro rollback ${target} --force\``)
  }

  const was = installedOuro(deps)
  const pin: VersionIntent = { schemaVersion: 1, mode: "pinned", targetVersion: target, pinnedAt: new Date(now(deps)).toISOString(), reason: "rollback" }
  const before: VersionIntent = deps.readVersionIntent?.() ?? { schemaVersion: 1, mode: "latest", targetVersion: was ?? target }
  writeVersionIntentWithRecoveryLauncher(deps, pin)
  // Switching to the version already in place would forget the earlier one.
  if (target !== was) {
    try {
      deps.activateCliVersion!(target)
    } catch (error) {
      // The launcher follows the pin, so one left behind would switch on the next command after this one said it didn't.
      writeVersionIntentWithRecoveryLauncher(deps, before)
      throw error
    }
  }
  return { ok: true, text: `ouro: ${target === was ? `${target} is already installed` : `rolled back to ${target} (was ${was ?? "unknown"})`}${left.length > 0 ? `; this machine left the presence roster of ${left.join(", ")}, so their shared senses stay with home` : ""}. It ${stays(pinHoldsUntil(pin, now(deps))!)}` }
}

/**
 * A daemon below presence knows only `home`: leave every roster first and publish it, so peers
 * fall back to home before this machine runs shared senses under the home lease.
 */
async function leaveRosters(target: string, deps: OuroCliDeps): Promise<{ left: string[]; unpublished: string[] }> {
  const left: string[] = []
  const unpublished: string[] = []
  const identity = compareVersions(target, PRESENCE_FIRST_VERSION) < 0 ? readMachineIdentity(providerCliHomeDir(deps)) : null
  if (!identity) return { left, unpublished }
  /* v8 ignore next -- production default: uses real bundles root @preserve */
  const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
  for (const { name: agent } of listAllBundleAgents({ bundlesRoot, machineId: identity.machineId })) {
    const agentRoot = path.join(bundlesRoot, `${agent}.ouro`)
    if (!fs.existsSync(path.join(agentRoot, "presence", `${identity.machineId}.json`))) continue
    const published = await leavePresence(agentRoot, identity.machineId, async () => {
      const sync = readAgentSyncConfigForCliMutation(agent, deps)
      return !sync.enabled || (await syncNow(agentRoot, sync, agent, deps.syncLockWaitMs ?? CLI_SYNC_LOCK_WAIT_MS)).ok
    })
    left.push(agent)
    if (!published) unpublished.push(agent)
  }
  return { left, unpublished }
}
