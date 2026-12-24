// `ouro update`: brings both programs on this machine, `ouro` and ouro-v2, to their newest release. Each updates itself
// the way its own command does; this runs both and lets neither one's failure stop or hide the other's.
import gt from "semver/functions/gt"
import valid from "semver/functions/valid"
import { emitNervesEvent } from "../../nerves/runtime"
import { pinHoldsUntil } from "../versioning/self-update"
import { readUpdateState } from "../versioning/update-state"
import { runCliUpdateCheckWithTimeout, SELF_UPDATE_FAILURE_OUTCOMES, updaterAgentLine, v2Missing } from "./cli-exec"
import type { OuroCliCommand, OuroCliDeps } from "./cli-types"
import { runV2Command } from "./v2-daemon"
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
    ouro = command.check ? await checkOuro(deps) : await updateOuro(deps)
  } catch (error) {
    ouro = { ok: false, text: `ouro: ${command.check ? "couldn't check" : "not updated"}: ${error instanceof Error ? error.message : String(error)}` }
  }
  deps.writeStdout(ouro.text)
  if (!ouro.ok) deps.setExitCode?.(1)

  const [v2Agent] = v2AgentsHere(deps)
  if (v2Agent && !command.check) deps.writeStdout("Updating ouro-v2.")
  /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
  const exitCode = await (deps.runV2Command ?? runV2Command)("update", ["update", ...(command.check ? ["--check"] : [])])
  emitNervesEvent({ component: "daemon", event: "daemon.update_everything_end", message: "updated ouro and ouro-v2", meta: { ouro: ouro.ok, ouroV2: exitCode } })
  if (exitCode === null) {
    if (v2Agent) throw v2Missing(`${v2Agent.name} runs on ouro-v2`, `ouro-v2 was${command.check ? "n't checked" : "n't updated"}`, `update${command.check ? " --check" : ""}`)
  } else if (exitCode !== 0) {
    deps.setExitCode?.(exitCode)
  }
  return ouro.text
}

async function updateOuro(deps: OuroCliDeps): Promise<Part> {
  if (!deps.runSelfUpdate) return { ok: false, text: "ouro: not updated: it can't update itself in this runtime" }
  const result = await deps.runSelfUpdate()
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
  if (!(installed ? gt(result.latestVersion, installed) : result.available)) return { ok: true, text: `ouro: up to date (latest ${result.latestVersion})` }
  const { latestVersion } = result
  if (readUpdateState({ homeDir: deps.homeDir })?.failedVersions.includes(latestVersion)) {
    return { ok: true, text: `ouro: ${latestVersion} is out, but it failed its checks on this machine, so ouro stays${installed ? ` on ${installed}` : ""} until a newer release` }
  }
  const pin = deps.readVersionIntent?.() ?? null
  const until = pinHoldsUntil(pin, Date.now())
  const pinned = pin && until ? `, but ouro is pinned to ${pin.targetVersion} until ${new Date(until).toISOString()}: ouro up --latest ends the pin` : ""
  return { ok: true, text: `ouro: update available: ${installed ? `${installed} -> ` : ""}${latestVersion}${pinned}` }
}
