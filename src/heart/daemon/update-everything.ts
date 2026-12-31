// `ouro update`: brings both programs on this machine, `ouro` and ouro-v2, to their newest release. Each updates itself
// the way its own command does; this runs both and lets neither one's failure stop or hide the other's.
import gt from "semver/functions/gt"
import valid from "semver/functions/valid"
import { emitNervesEvent } from "../../nerves/runtime"
import { pinHoldsUntil } from "../versioning/self-update"
import { readUpdateState, SELF_UPDATE_FAILURE_OUTCOMES } from "../versioning/update-state"
import { getOuroV2, runCliUpdateCheckWithTimeout, updaterAgentLine, v2Missing, writeVersionIntentWithRecoveryLauncher } from "./cli-exec"
import type { OuroCliCommand, OuroCliDeps } from "./cli-types"
import { findLiveV2Daemon, runV2Command } from "./v2-daemon"
import { v2AgentsHere } from "./v2-lifecycle"

type UpdateCommand = Extract<OuroCliCommand, { kind: "update" }>

interface Part {
  ok: boolean
  text: string
}

export async function updateEverything(command: UpdateCommand, deps: OuroCliDeps): Promise<string> {
  emitNervesEvent({ component: "daemon", event: "daemon.update_everything_start", message: "updating ouro and ouro-v2", meta: { check: command.check === true } })
  // An install can take minutes with nothing else to show, and silence reads as a hang.
  if (!command.check) deps.writeStdout("Updating ouro. This can take a few minutes.")
  let ouro: Part
  try {
    ouro = command.check ? await checkOuro(deps) : await updateOuro(deps, command.version)
  } catch (error) {
    ouro = { ok: false, text: `ouro: ${command.check ? "couldn't check" : "not updated"}: ${error instanceof Error ? error.message : String(error)}` }
  }
  deps.writeStdout(ouro.text)
  if (!ouro.ok) deps.setExitCode?.(1)

  if (command.version) {
    emitNervesEvent({ component: "daemon", event: "daemon.update_everything_end", message: "requested an installed ouro release", meta: { ouro: ouro.ok, version: command.version } })
    return ouro.text
  }
  const [v2Agent] = v2AgentsHere(deps)
  if (v2Agent && !command.check) deps.writeStdout("Updating ouro-v2.")
  /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
  let exitCode = await (deps.runV2Command ?? runV2Command)("update", ["update", ...(command.check ? ["--check"] : [])])
  // One that runs has a program somewhere else, which a second one here wouldn't update. Installing it brings the newest.
  const elsewhere = v2AgentsHere(deps).some((agent) => findLiveV2Daemon(agent.bundleRoot))
  if (exitCode === null && v2Agent && !elsewhere && !command.check && await getOuroV2(`${v2Agent.name} can't run`, deps)) exitCode = 0
  emitNervesEvent({ component: "daemon", event: "daemon.update_everything_end", message: "updated ouro and ouro-v2", meta: { ouro: ouro.ok, ouroV2: exitCode } })
  if (exitCode === null) {
    if (v2Agent) throw v2Missing(`${v2Agent.name} runs on ouro-v2`, `ouro-v2 was${command.check ? "n't checked" : "n't updated"}`, `update${command.check ? " --check" : ""}`, ...(elsewhere ? [false] : []))
  } else if (exitCode !== 0) {
    deps.setExitCode?.(exitCode)
  }
  return ouro.text
}

async function updateOuro(deps: OuroCliDeps, version?: string): Promise<Part> {
  if (!deps.runSelfUpdate) return { ok: false, text: "ouro: not updated: it can't update itself in this runtime" }
  if (version) {
    const result = await deps.runSelfUpdate(version)
    const ok = result.outcome === "updated"
    return { ok, text: `ouro: ${ok ? "" : "not switched: "}${result.summary}` }
  }
  let result = await deps.runSelfUpdate()
  // Typing `ouro update` ends the wait after a rollback, as it does for ouro-v2; an update that then couldn't run puts it back.
  const pin = result.outcome === "pinned" ? deps.readVersionIntent?.() : null
  if (pin) {
    writeVersionIntentWithRecoveryLauncher(deps, { schemaVersion: 1, mode: "latest", targetVersion: pin.targetVersion })
    let ran = false
    try {
      result = await deps.runSelfUpdate()
      ran = !["unreachable", "install-failed", "install-timed-out", "busy"].includes(result.outcome)
    } finally {
      if (!ran) writeVersionIntentWithRecoveryLauncher(deps, pin)
    }
  }
  const ok = !SELF_UPDATE_FAILURE_OUTCOMES.has(result.outcome)
  const updater = updaterAgentLine(deps)
  return { ok, text: [`ouro: ${ok ? "" : "not updated: "}${result.summary}`, ...(updater ? [updater] : [])].join("\n") }
}

async function checkOuro(deps: OuroCliDeps): Promise<Part> {
  if (!deps.checkForCliUpdate) return { ok: false, text: "ouro: couldn't check: it can't look for updates in this runtime" }
  const { result } = await runCliUpdateCheckWithTimeout(deps.checkForCliUpdate, deps.updateCheckTimeoutMs)
  if (!result.latestVersion) return { ok: false, text: `ouro: couldn't check: ${result.error ?? "no release source answered"}` }
  // The update installs over the installed version, which isn't always the one running this (a checkout, an old shell).
  const installed = valid(deps.getCurrentCliVersion?.() ?? null)
  const { latestVersion } = result
  const newer = installed ? gt(latestVersion, installed) : result.available
  if (!newer) {
    // A mirror can show that an update exists, but it can lag too far behind to rule one out.
    if (result.unanswered?.includes("npmjs") && result.unanswered.includes("github")) {
      return { ok: false, text: "ouro: couldn't check the latest release on npmjs or GitHub. The npm mirror may be out of date. Retry: ouro update --check" }
    }
    return { ok: true, text: `ouro: up to date (latest ${latestVersion})` }
  }
  if (readUpdateState({ homeDir: deps.homeDir })?.failedVersions.includes(latestVersion)) {
    return { ok: true, text: `ouro: ${latestVersion} is out, but it failed its checks on this machine, so ouro stays${installed ? ` on ${installed}` : ""} until a newer release` }
  }
  const pin = deps.readVersionIntent?.() ?? null
  const until = pinHoldsUntil(pin, Date.now())
  const pinned = pin && until ? `, but ouro stays on ${pin.targetVersion} until ${new Date(until).toISOString()} because of a rollback: ouro update ends the wait` : ""
  return { ok: true, text: `ouro: update available: ${installed ? `${installed} -> ` : ""}${latestVersion}${pinned}` }
}
