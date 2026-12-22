// `ouro vault escrow`, `ouro vault unlock --from-escrow` and the re-seal after a vault unlock changes: the CLI side of
// the buddy escrow in repertoire/vault-escrow.
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { ready, type Sodium } from "@ouro.bot/friends/a2a-client"
import { emitNervesEvent } from "../../nerves/runtime"
import { readAgentConfigForAgent } from "../auth/auth-flow"
import { getAgentBundlesRoot, resolveVaultConfig } from "../identity"
import { a2aKeySlot } from "../../a2a/key-store"
import { readVaultUnlockSecret } from "../../repertoire/vault-unlock"
import {
  createBundleReader, escrowNotConfiguredMessage, openHeldCopy, readEscrowBuddies, runCommand, runEscrow, sealForBuddies, v2SeedSource,
  type BundleReader, type EscrowBuddy, type EscrowBuddyReport, type EscrowContext, type OwnerSecret, type SeedSource,
} from "../../repertoire/vault-escrow"

/** What tests swap for fakes; each defaults to the real thing. */
export interface VaultEscrowDeps {
  bundleReader?: (buddies: EscrowBuddy[], bundlesRoot: string) => BundleReader
  seedSources?: (agent: string) => SeedSource[]
  sodium?: Sodium
  now?: () => Date
}

export interface VaultEscrowCliDeps {
  bundlesRoot?: string
  homeDir?: string
  vaultEscrow?: VaultEscrowDeps
}

interface ResolvedEscrowDeps {
  bundlesRoot: string
  bundleReader: (buddies: EscrowBuddy[], bundlesRoot: string) => BundleReader
  seedSources: (agent: string) => SeedSource[]
  sodium: () => Promise<Sodium>
  now: () => Date
}

/* v8 ignore start -- the real defaults: this machine's bundles, ssh, the v2 binary and the keychain; tests inject fakes @preserve */
function resolveEscrowDeps(deps: VaultEscrowCliDeps): ResolvedEscrowDeps {
  const homeDir = deps.homeDir ?? os.homedir()
  const injected = deps.vaultEscrow ?? {}
  return {
    bundlesRoot: deps.bundlesRoot ?? getAgentBundlesRoot(),
    bundleReader: injected.bundleReader ?? ((buddies, bundlesRoot) => createBundleReader({ buddies, bundlesRoot })),
    seedSources: injected.seedSources ?? ((agent) => {
      const v1 = a2aKeySlot(agent, { homeDir })
      return [
        v2SeedSource(agent, { privateDir: path.join(homeDir, ".ouro-cli", "a2a", "escrow"), run: runCommand }),
        { describe: `the v1 keychain slot ${v1.describe}`, read: () => v1.read() },
      ]
    }),
    sodium: injected.sodium ? async () => injected.sodium! : ready,
    now: injected.now ?? (() => new Date()),
  }
}
/* v8 ignore stop @preserve */

/** My unlock secret from this machine's local stores, with when a file store last changed. */
function readLocalOwnerSecret(agent: string, vault: { email: string; serverUrl: string }, homeDir: string | undefined): OwnerSecret {
  const read = readVaultUnlockSecret({ agentName: agent, ...vault }, { homeDir })
  let changedAt: Date | undefined
  try {
    changedAt = fs.statSync(read.store.location).mtime
  } catch {
    changedAt = undefined
  }
  return { secret: read.secret, account: `${vault.serverUrl}:${vault.email}`, ...(changedAt ? { changedAt } : {}) }
}

function readBuddies(agent: string, bundlesRoot: string): { configPath: string; vault: unknown; buddies: EscrowBuddy[] } {
  const { configPath, config } = readAgentConfigForAgent(agent, bundlesRoot)
  return { configPath, vault: config.vault, buddies: readEscrowBuddies(config.vault, configPath) }
}

async function escrowContext(
  agent: string,
  deps: VaultEscrowCliDeps,
  read: { vault: unknown; buddies: EscrowBuddy[] },
): Promise<{ ctx: EscrowContext; owner: () => OwnerSecret | Error }> {
  const resolved = resolveEscrowDeps(deps)
  const ctx: EscrowContext = {
    me: agent,
    myBundleRoot: path.join(resolved.bundlesRoot, `${agent}.ouro`),
    buddies: read.buddies,
    reader: resolved.bundleReader(read.buddies, resolved.bundlesRoot),
    sodium: await resolved.sodium(),
    seedSources: () => resolved.seedSources(agent),
    now: resolved.now,
  }
  const owner = (): OwnerSecret | Error => {
    try {
      return readLocalOwnerSecret(agent, resolveVaultConfig(agent, read.vault as Parameters<typeof resolveVaultConfig>[1]), deps.homeDir)
    } catch (error) {
      return error as Error
    }
  }
  return { ctx, owner }
}

function reportLines(agent: string, reports: EscrowBuddyReport[]): string[] {
  return [
    `vault escrow for ${agent}`,
    ...reports.flatMap((report) => [
      `${report.buddy}:`,
      `  your copy: ${report.seal.message}`,
      `  ${report.buddy} has it: ${report.receipt.message}`,
      `  ${report.buddy}'s copy: ${report.hold.message}`,
    ]),
    "secret values were not printed",
  ]
}

/** `ouro vault escrow`: both sides for every buddy. Fails (exit 1) when any buddy's step failed. */
export async function executeVaultEscrow(
  command: { agent: string; json?: boolean },
  deps: VaultEscrowCliDeps & { writeStdout: (text: string) => void; setExitCode?: (code: number) => void },
): Promise<string> {
  const read = readBuddies(command.agent, resolveEscrowDeps(deps).bundlesRoot)
  if (read.buddies.length === 0) throw new Error(escrowNotConfiguredMessage(command.agent, read.configPath))
  const { ctx, owner } = await escrowContext(command.agent, deps, read)
  const reports = runEscrow(ctx, owner())
  const ok = reports.every((report) => report.seal.ok && report.hold.ok)
  if (!ok) deps.setExitCode?.(1)
  const message = command.json
    ? JSON.stringify({ agent: command.agent, ok, buddies: reports }, null, 2)
    : reportLines(command.agent, reports).join("\n")
  deps.writeStdout(message)
  return message
}

/** The unlock secret the copy `buddy` holds for `agent`, opened with `agent`'s current key. */
export async function readUnlockSecretFromEscrow(agent: string, buddy: string, deps: VaultEscrowCliDeps): Promise<string> {
  const { ctx } = await escrowContext(agent, deps, readBuddies(agent, resolveEscrowDeps(deps).bundlesRoot))
  return openHeldCopy(ctx, buddy)
}

/**
 * After the vault unlock secret is stored again, seals it afresh to every buddy. Best effort: never throws, so the
 * command that stored the secret keeps its success. Null when the agent has no buddies.
 */
export async function resealEscrowAfterUnlockChange(agent: string, deps: VaultEscrowCliDeps): Promise<string | null> {
  const rerun = `ouro vault escrow --agent ${agent}`
  const bundlesRoot = resolveEscrowDeps(deps).bundlesRoot
  let configPath: string
  let config: { vault?: unknown }
  try {
    ({ configPath, config } = readAgentConfigForAgent(agent, bundlesRoot))
  } catch {
    // No readable agent.json, so no buddies configured: nothing to refresh.
    return null
  }
  try {
    const buddies = readEscrowBuddies(config.vault, configPath)
    if (buddies.length === 0) return null
    const { ctx, owner } = await escrowContext(agent, deps, { vault: config.vault, buddies })
    const steps = sealForBuddies(ctx, owner(), { force: true })
    const failed = steps.filter(({ step }) => !step.ok)
    if (failed.length === 0) return `escrow: sealed your new vault unlock secret to ${steps.map(({ buddy }) => buddy).join(", ")}`
    return `escrow: couldn't refresh the copy for ${failed.map(({ buddy, step }) => `${buddy} (${step.message})`).join("; ")} This command itself succeeded; run \`${rerun}\` once that is fixed.`
  } catch (error) {
    emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.vault_escrow_reseal_error", message: "could not re-seal the vault unlock secret to the buddies", meta: { agent, reason: (error as Error).message } })
    return `escrow: couldn't refresh the buddy copies (${(error as Error).message}). This command itself succeeded; run \`${rerun}\` once that is fixed.`
  }
}
