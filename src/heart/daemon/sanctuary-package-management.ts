import * as path from "node:path"
import { emitNervesEvent } from "../../nerves/runtime"
import { isButlerAgent, managedButlerAgent, type ButlerAgentName } from "../butler-agent"
import {
  ensureSanctuaryPackageManagedBundle,
  inspectSanctuaryDirectoryFromBase,
  sanctuaryDirectoriesShareIdentity,
  bundleSyncEnabled,
  writeSanctuaryGitExclude,
  type SanctuaryPackageManagedBundleInspection,
} from "./sanctuary-bundle-migration"
import { DaemonPreparationFailure } from "./daemon-bootstrap-startup"

const RECOVERY_GUIDANCE = {
  restart_from_verified_release: "restart Ouro Butler from its verified release so the installed bundle can finish updating",
  run_verified_update_recovery: "resume the reviewed Butler update recovery procedure",
  roll_back_or_install_verified_release: "roll back to a verified Ouro Butler release or install that release again",
} as const

/** What stops the start when the Butler's packaged bundle can't be prepared, and what a person does about it. */
export function createSanctuaryBundlePreparationFailure(action: keyof typeof RECOVERY_GUIDANCE): Error {
  return new DaemonPreparationFailure(`Ouro Butler's installation needs attention\n  human-required: ${RECOVERY_GUIDANCE[action]}`)
}

export type SanctuaryPackageManagementDecision =
  | { kind: "inactive" }
  | { kind: "active"; packageRoot: string; agentRoot: string; runtimePackageVersion: string }
  | { kind: "invalid"; failure: Error }

/** The packaged starter bundle stays at deploy/unraid/sanctuary.ouro; the live bundle is named for the agent (`butler` or `sanctuary`). */
export function resolveSanctuaryPackageManagedRoots(input: { repoRoot: string; bundlesRoot: string; agent?: ButlerAgentName }): { packageRoot: string; agentRoot: string } {
  return {
    packageRoot: path.join(input.repoRoot, "deploy", "unraid", "sanctuary.ouro"),
    agentRoot: path.join(input.bundlesRoot, `${input.agent ?? "sanctuary"}.ouro`),
  }
}

function invalidDecision(): SanctuaryPackageManagementDecision {
  return { kind: "invalid", failure: createSanctuaryBundlePreparationFailure("roll_back_or_install_verified_release") }
}

export function resolveSanctuaryPackageManagementActivation(input: {
  mode: "dev" | "production"
  argv: string[]
  managedAgents: readonly string[]
  repoRoot: string
  bundlesRoot: string
  runtimePackageVersion: string
}): SanctuaryPackageManagementDecision {
  if (input.mode !== "production") return { kind: "inactive" }
  const indices = input.argv.flatMap((value, index) => value === "--package-managed-agent" ? [index] : [])
  if (indices.length === 0) return { kind: "inactive" }
  if (indices.length !== 1) return invalidDecision()
  const value = input.argv[indices[0]! + 1]
  // The flag names the Butler; the one bundle this daemon manages says which name it has. Two Butler bundles never boot.
  const agent = input.managedAgents.length === 1 ? managedButlerAgent(input.managedAgents) : null
  if (!isButlerAgent(value) || !agent) return invalidDecision()
  if (!path.isAbsolute(input.repoRoot) || !path.isAbsolute(input.bundlesRoot) || input.runtimePackageVersion.trim() !== input.runtimePackageVersion || input.runtimePackageVersion.length === 0) return invalidDecision()
  const roots = resolveSanctuaryPackageManagedRoots({ ...input, agent })
  try {
    const packageIdentity = inspectSanctuaryDirectoryFromBase(input.repoRoot, ["deploy", "unraid", "sanctuary.ouro"])
    const agentIdentity = inspectSanctuaryDirectoryFromBase(input.bundlesRoot, [`${agent}.ouro`])
    if (!packageIdentity || !agentIdentity || sanctuaryDirectoriesShareIdentity(packageIdentity, agentIdentity)) return invalidDecision()
  } catch {
    return invalidDecision()
  }
  return { kind: "active", ...roots, runtimePackageVersion: input.runtimePackageVersion }
}

export function requireSanctuaryPackageManagementDecision(decision: SanctuaryPackageManagementDecision): asserts decision is Exclude<SanctuaryPackageManagementDecision, { kind: "invalid" }> {
  if (decision.kind === "invalid") throw decision.failure
}

export function prepareSanctuaryPackageManagedBundle(
  decision: SanctuaryPackageManagementDecision,
  deps: { ensure?: typeof ensureSanctuaryPackageManagedBundle; writeGitExclude?: typeof writeSanctuaryGitExclude; syncEnabled?: typeof bundleSyncEnabled } = {},
): SanctuaryPackageManagedBundleInspection | undefined {
  requireSanctuaryPackageManagementDecision(decision)
  if (decision.kind === "inactive") return undefined
  let inspection: SanctuaryPackageManagedBundleInspection
  try {
    inspection = (deps.ensure ?? ensureSanctuaryPackageManagedBundle)({
      packageRoot: decision.packageRoot,
      agentRoot: decision.agentRoot,
      runtimePackageVersion: decision.runtimePackageVersion,
    })
  } catch {
    throw createSanctuaryBundlePreparationFailure("run_verified_update_recovery")
  }
  if (!inspection.ok || !inspection.data.ready) {
    const action = inspection.ok ? inspection.data.repair.action : inspection.error.repair.action
    throw createSanctuaryBundlePreparationFailure(action === "none" ? "run_verified_update_recovery" : action)
  }
  // With sync on, a missing exclude would commit secrets and package-managed files, so that bundle does not boot.
  // With sync off nothing is committed, so the failure is logged and the boot goes on.
  try {
    (deps.writeGitExclude ?? writeSanctuaryGitExclude)(decision.agentRoot)
  } catch (error) {
    if ((deps.syncEnabled ?? bundleSyncEnabled)(decision.agentRoot)) throw createSanctuaryBundlePreparationFailure("run_verified_update_recovery")
    emitNervesEvent({ level: "warn", component: "daemon", event: "daemon.sanctuary_git_exclude_failed", message: "could not write the bundle's git exclude; sync is off, so the boot continues", meta: { reason: error instanceof Error ? error.message : String(error) } })
  }
  emitNervesEvent({ component: "daemon", event: "daemon.sanctuary_package_management_prepared", message: "prepared Sanctuary package-managed bundle", meta: { runtimePackageVersion: inspection.data.runtimePackageVersion, journalState: inspection.data.journalState } })
  return inspection
}
