import * as fs from "fs"
import * as path from "path"
import { PROVIDER_CREDENTIALS, type AgentConfig, type AgentProvider } from "../identity"
import { emitNervesEvent } from "../../nerves/runtime"
import type { PingResult, ProviderPingOptions } from "../provider-ping"
import { getDefaultModelForProvider } from "../provider-models"
import { withV1LaneKeys } from "../lane-keys"
import type { ProviderLane } from "../provider-lanes"
import {
  refreshProviderCredentialPool,
  type ProviderCredentialPool,
  type ProviderCredentialRecord,
} from "../provider-credentials"
import type { ProviderChainEntry } from "../provider-fallback"
import { recordProviderLaneReadiness } from "../provider-readiness-cache"
import { isCredentialVaultNotConfiguredError, vaultCreateRecoverFix, vaultUnlockReplaceRecoverFix } from "../../repertoire/vault-unlock"
import {
  providerLiveCheckFix,
  providerCredentialMissingIssue,
  providerLiveCheckFailedIssue,
  vaultLockedIssue,
  vaultUnconfiguredIssue,
  type AgentReadinessIssue,
} from "./readiness-repair"
import { createProviderPingProgressReporter } from "./provider-ping-progress"
import { shellArg } from "./mcp-canary"

export interface ConfigCheckResult {
  ok: boolean
  error?: string
  fix?: string
  issue?: AgentReadinessIssue
  /** The vault didn't answer (network/timeout); never set for an auth rejection or a locked vault. */
  vaultUnreachable?: boolean
  /** The vault answered but refused the secret saved on this machine. */
  vaultUnlockRejected?: boolean
  /** The vault answered; the provider itself failed its live check. */
  providerFailure?: boolean
  /** The provider's own words may repeat part of the key, as a refusal of one can, so a start that this stops doesn't print or file them. */
  mayQuoteKey?: boolean
  /** With `tryBackups`: a main provider failed, and this entry of the agent's own fallback chain answered in its place. */
  backup?: ProviderChainEntry
  /** With `tryBackups`: a main provider failed in a way turns fall back on, and no backup answered either. */
  backupsFailed?: boolean
}

export type ProviderPing = (
  provider: AgentProvider,
  config: Record<string, unknown>,
  options?: ProviderPingOptions,
) => Promise<PingResult>

export interface LiveConfigCheckDeps {
  pingProvider?: ProviderPing
  homeDir?: string
  onProgress?: (message: string) => void
  providerPingOptions?: Pick<ProviderPingOptions, "attemptPolicy" | "timeoutMs">
  recordReadiness?: boolean
  /** When a main provider fails, ask the agent's `providerFallback` chain too, as a turn would. */
  tryBackups?: boolean
}

type FacingName = "humanFacing" | "agentFacing"
type SelectedProvider = { facing: FacingName; lane: ProviderLane; provider: AgentProvider; model: string }
type ProviderBindings = Record<ProviderLane, SelectedProvider>

const LANES: Array<{ lane: ProviderLane; facing: FacingName }> = [
  { lane: "outward", facing: "humanFacing" },
  { lane: "inner", facing: "agentFacing" },
]

function isAgentProvider(value: string): value is AgentProvider {
  return Object.prototype.hasOwnProperty.call(PROVIDER_CREDENTIALS, value)
}

function agentRootFor(agentName: string, bundlesRoot: string): string {
  return path.join(bundlesRoot, `${agentName}.ouro`)
}

function configPathFor(agentName: string, bundlesRoot: string): string {
  return path.join(agentRootFor(agentName, bundlesRoot), "agent.json")
}

function laneForFacing(facing: FacingName): ProviderLane {
  return facing === "humanFacing" ? "outward" : "inner"
}

function resolveFacingProvider(
  parsed: Record<string, unknown>,
  facing: FacingName,
  agentName: string,
  agentJsonPath: string,
): { ok: true; selected: SelectedProvider } | { ok: false; result: ConfigCheckResult } {
  const raw = parsed[facing]
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    return {
      ok: false,
      result: {
        ok: false,
        error: `agent.json for '${agentName}' is missing ${facing}.provider`,
        fix: `Add ${facing}: { provider, model } to ${agentJsonPath}. Valid providers: ${Object.keys(PROVIDER_CREDENTIALS).join(", ")}`,
      },
    }
  }

  const provider = (raw as Record<string, unknown>).provider
  if (typeof provider !== "string" || provider.length === 0) {
    return {
      ok: false,
      result: {
        ok: false,
        error: `agent.json for '${agentName}' is missing ${facing}.provider`,
        fix: `Set ${facing}.provider in ${agentJsonPath}. Valid providers: ${Object.keys(PROVIDER_CREDENTIALS).join(", ")}`,
      },
    }
  }

  if (!isAgentProvider(provider)) {
    return {
      ok: false,
      result: {
        ok: false,
        error: `Unknown provider '${provider}' in ${facing}.provider for '${agentName}'`,
        fix: `Set ${facing}.provider to one of: ${Object.keys(PROVIDER_CREDENTIALS).join(", ")}`,
      },
    }
  }

  const rawModel = (raw as Record<string, unknown>).model
  const model = typeof rawModel === "string" && rawModel.trim().length > 0
    ? rawModel.trim()
    : getDefaultModelForProvider(provider)

  return { ok: true, selected: { facing, lane: laneForFacing(facing), provider, model } }
}

type AgentConfigReadResult =
  | { ok: true; disabled: false; agentJsonPath: string; parsed: Record<string, unknown> }
  | { ok: true; disabled: true; agentJsonPath: string; parsed: Record<string, unknown> }
  | { ok: false; result: ConfigCheckResult }

function validatePrivateRuntimeConfig(agentName: string, agentJsonPath: string, parsed: Record<string, unknown>): ConfigCheckResult | null {
  const privateRuntime = parsed.privateRuntime
  if (privateRuntime === undefined) return null
  if (!privateRuntime || typeof privateRuntime !== "object" || Array.isArray(privateRuntime)) {
    return {
      ok: false,
      error: `agent.json for '${agentName}' has invalid privateRuntime config; privateRuntime must be an object.`,
      fix: `Use privateRuntime only for private-runtime policy such as { autoStart: false } in ${agentJsonPath}. Provider/model selection belongs to the inner lane: ouro use --agent ${shellArg(agentName)} --lane inner --provider <provider> --model <model>.`,
    }
  }

  const privateRuntimeRecord = privateRuntime as Record<string, unknown>
  const forbidden = ["provider", "model"].filter((key) => Object.prototype.hasOwnProperty.call(privateRuntimeRecord, key))
  if (forbidden.length === 0) return null

  return {
    ok: false,
    error: `agent.json for '${agentName}' cannot set ${forbidden.map((key) => `privateRuntime.${key}`).join(" or ")}; privateRuntime cannot select providers or models.`,
    fix: `Remove ${forbidden.map((key) => `privateRuntime.${key}`).join(" and ")} from ${agentJsonPath}. Provider/model selection belongs to the inner lane: ouro use --agent ${shellArg(agentName)} --lane inner --provider <provider> --model <model>.`,
  }
}

function readAgentConfigForProviderCheck(
  agentName: string,
  bundlesRoot: string,
): AgentConfigReadResult {
  const agentJsonPath = configPathFor(agentName, bundlesRoot)
  let raw: string
  try {
    raw = fs.readFileSync(agentJsonPath, "utf-8")
  } catch {
    return {
      ok: false,
      result: {
        ok: false,
        error: `agent.json not found at ${agentJsonPath}`,
        fix: `Run 'ouro hatch ${agentName}' to create the agent bundle, or verify that ${bundlesRoot}/${agentName}.ouro/ exists.`,
      },
    }
  }

  let parsed: Record<string, unknown>
  try {
    parsed = JSON.parse(raw) as Record<string, unknown>
  } catch {
    return {
      ok: false,
      result: {
        ok: false,
        error: `agent.json at ${agentJsonPath} contains invalid JSON`,
        fix: `Open ${agentJsonPath} and fix the JSON syntax.`,
      },
    }
  }

  if (parsed.enabled === false) {
    return { ok: true, disabled: true, agentJsonPath, parsed }
  }

  const privateRuntimeError = validatePrivateRuntimeConfig(agentName, agentJsonPath, parsed)
  if (privateRuntimeError) return { ok: false, result: privateRuntimeError }

  return { ok: true, disabled: false, agentJsonPath, parsed: withV1LaneKeys(parsed) }
}

type ProviderSelectionResult =
  | { ok: true; disabled: false; agentRoot: string; bindings: ProviderBindings; fallbacks: ProviderChainEntry[] }
  | { ok: true; disabled: true }
  | { ok: false; result: ConfigCheckResult }

function readProviderSelectionForCheck(
  agentName: string,
  bundlesRoot: string,
): ProviderSelectionResult {
  const configResult = readAgentConfigForProviderCheck(agentName, bundlesRoot)
  if (!configResult.ok) return { ok: false, result: configResult.result }
  if (configResult.disabled) return { ok: true, disabled: true }

  const bindings = {} as ProviderBindings
  for (const { lane, facing } of LANES) {
    const selected = resolveFacingProvider(configResult.parsed, facing, agentName, configResult.agentJsonPath)
    if (!selected.ok) return { ok: false, result: selected.result }
    bindings[lane] = selected.selected
  }

  return {
    ok: true,
    disabled: false,
    agentRoot: agentRootFor(agentName, bundlesRoot),
    bindings,
    fallbacks: readFallbacks(configResult.parsed.providerFallback),
  }
}

/** The usable `providerFallback` entries. Loading the agent's config reports the others; here they are only not asked. */
function readFallbacks(raw: unknown): ProviderChainEntry[] {
  if (!Array.isArray(raw)) return []
  return raw.flatMap((entry: { provider?: unknown; model?: unknown } | null) =>
    typeof entry?.provider === "string" && isAgentProvider(entry.provider) && typeof entry.model === "string"
      ? [{ provider: entry.provider, model: entry.model }]
      : [])
}

function providerCredentialConfig(record: ProviderCredentialRecord): Record<string, unknown> {
  return {
    ...record.credentials,
    ...record.config,
  }
}

function pingAttemptCount(result: PingResult): number | undefined {
  if (Array.isArray(result.attempts)) return result.attempts.length
  return undefined
}

function missingCredentialResult(
  agentName: string,
  lane: ProviderLane,
  provider: AgentProvider,
  model: string,
  credentialPath: string,
): ConfigCheckResult {
  return {
    ok: false,
    error: `${lane} provider ${provider} model ${model} has no credentials in ${agentName}'s vault at ${credentialPath}`,
    fix: `Run 'ouro auth --agent ${agentName} --provider ${provider}' to authenticate.`,
    issue: providerCredentialMissingIssue({
      agentName,
      lane,
      provider,
      model,
      credentialPath,
    }),
  }
}

export function isTransientVaultError(error: string): boolean {
  const normalized = error.toLowerCase()
  return (
    normalized.includes("timed out") ||
    normalized.includes("econnrefused") ||
    normalized.includes("econnreset") ||
    normalized.includes("enotfound") ||
    normalized.includes("eai_again") ||
    normalized.includes("ehostunreach") ||
    normalized.includes("socket hang up") ||
    normalized.includes("etimedout")
  )
}

function invalidPoolResult(
  agentName: string,
  lane: ProviderLane,
  provider: AgentProvider,
  model: string,
  pool: { ok: false; reason: "invalid" | "unavailable"; poolPath: string; error: string },
): ConfigCheckResult {
  if (pool.reason === "unavailable" && /^bw CLI error:.*\bCannot find module\b/s.test(pool.error)) {
    const summary = `${agentName}: local Bitwarden CLI installation is incomplete (missing Node.js module)`
    const fix = "Repair the Bitwarden CLI selected by Ouro (normally its bundled copy), run 'ouro doctor', then retry 'ouro up'. A working 'bw --version' on PATH does not validate Ouro's bundled copy. Do not replace the vault or change provider credentials for this installation failure."
    return {
      ok: false,
      error: summary,
      fix,
      issue: {
        kind: "generic",
        severity: "blocked",
        actor: "agent-runnable",
        summary,
        detail: fix,
        actions: [{
          kind: "provider-retry",
          label: "Check the local Bitwarden CLI installation",
          command: "ouro doctor",
          actor: "agent-runnable",
          executable: false,
        }],
      },
    }
  }
  if (pool.reason === "unavailable" && isTransientVaultError(pool.error)) {
    return {
      ok: false,
      error: `${lane} provider ${provider} model ${model} cannot read provider credentials from ${agentName}'s vault: ${pool.error}`,
      fix: `Vault read timed out -- this usually resolves on retry. Run 'ouro up' again.`,
      vaultUnreachable: true,
    }
  }
  if (pool.reason === "unavailable" && isVaultLockedError(pool.error)) {
    return {
      ok: false,
      error: `${lane} provider ${provider} model ${model} cannot read provider credentials because ${agentName}'s credential vault is locked on this machine.`,
      fix: vaultUnlockOrRecoverFix(agentName),
      issue: vaultLockedIssue(agentName),
    }
  }
  if (pool.reason === "unavailable" && isCredentialVaultNotConfiguredError(pool.error)) {
    return {
      ok: false,
      error: `${lane} provider ${provider} model ${model} cannot read provider credentials because ${agentName}'s credential vault is not configured in agent.json.`,
      fix: vaultCreateRecoverFix(
        agentName,
        `Then run 'ouro auth --agent ${agentName} --provider ${provider}' and rerun 'ouro up'.`,
      ),
      issue: vaultUnconfiguredIssue(agentName),
    }
  }
  if (pool.reason === "unavailable" && !isVaultAuthRejection(pool.error)) {
    // Nothing says the saved unlock secret is wrong (a locked login keychain, a bw or server hiccup, an outage),
    // so asking a human to unlock the vault would be wrong; the daemon retries on its own.
    return {
      ok: false,
      error: `${lane} provider ${provider} model ${model} cannot read provider credentials from ${agentName}'s vault: ${pool.error}`,
      fix: `The vault or this machine's local unlock store is temporarily unavailable; Ouro keeps retrying on its own. If it persists, run 'ouro doctor'.`,
      vaultUnreachable: true,
    }
  }
  if (pool.reason === "invalid") {
    return {
      ok: false,
      error: `${lane} provider ${provider} model ${model} cannot read provider credentials from ${agentName}'s vault at ${pool.poolPath}: ${pool.error}`,
      fix: `Run 'ouro auth --agent ${agentName} --provider ${provider}' to rewrite this provider credential, then run 'ouro up' again.`,
    }
  }
  return {
    ok: false,
    vaultUnlockRejected: true,
    error: `${lane} provider ${provider} model ${model} cannot read provider credentials from ${agentName}'s vault at ${pool.poolPath}: ${pool.error}`,
    fix: vaultUnlockOrRecoverFix(agentName, `Then run 'ouro up' again. If the credential is missing or stale after unlock or recovery, run 'ouro auth --agent ${agentName} --provider ${provider}'.`),
  }
}

/** The vault server said the saved unlock secret is wrong: the one case where a human must act. */
function isVaultAuthRejection(error: string): boolean {
  return /rejected the saved|saved vault unlock secret|username or password is incorrect|invalid master password/i.test(error)
}

function isVaultLockedError(error: string): boolean {
  const normalized = error.toLowerCase()
  return /(?:ouro )?credential vault is locked|vault(?: is)? locked/.test(normalized)
}

export function vaultUnlockOrRecoverFix(agentName: string, nextStep = "Then run 'ouro up' again."): string {
  return vaultUnlockReplaceRecoverFix(agentName, nextStep)
}

function failedPingResult(
  agentName: string,
  lane: ProviderLane,
  provider: AgentProvider,
  model: string,
  result: Exclude<PingResult, { ok: true }>,
): ConfigCheckResult {
  return {
    ok: false,
    error: `${lane} provider ${provider} model ${model} failed live check: ${result.message}`,
    providerFailure: true,
    ...(result.classification === "auth-failure" || result.classification === "unknown" ? { mayQuoteKey: true } : {}),
    fix: providerLiveCheckFix({
      agentName,
      lane,
      provider,
      classification: result.classification,
    }),
    issue: providerLiveCheckFailedIssue({
      agentName,
      lane,
      provider,
      model,
      classification: result.classification,
      message: result.message,
    }),
  }
}

function credentialRecordForLane(
  pool: ProviderCredentialPool,
  provider: AgentProvider,
): ProviderCredentialRecord | undefined {
  return pool.providers[provider]
}

function laneAudienceLabel(lane: ProviderLane): string {
  return lane === "outward" ? "chat" : "inner lane"
}

function bindingLabel(binding: { provider: AgentProvider; model: string }): string {
  return `${binding.provider} / ${binding.model}`
}

function selectedProviderPlan(agentName: string, bindings: ProviderBindings): string {
  return [
    `${agentName}: checking the providers in agent.json`,
    ...LANES.map(({ lane }) => `- ${laneAudienceLabel(lane)}: ${bindingLabel(bindings[lane])}`),
  ].join("\n")
}

function selectedProvidersForBindings(bindings: ProviderBindings): AgentProvider[] {
  return [...new Set(LANES.map(({ lane }) => bindings[lane].provider))]
}

function mapVaultRefreshProgress(
  agentName: string,
  onProgress: (message: string) => void,
): (message: string) => void {
  return (message: string) => {
    if (message.startsWith("reading vault items for ")) {
      onProgress(`${agentName}: opening saved provider credentials in the vault`)
      return
    }
    const providerRead = message.match(/^reading ([a-z0-9-]+) credentials\.\.\.$/i)
    if (providerRead) {
      onProgress(`${agentName}: reading saved ${providerRead[1]} credentials`)
      return
    }
    if (message === "parsing provider credentials...") {
      onProgress(`${agentName}: organizing saved provider credentials`)
    }
  }
}

function providerPingSubject(agentName: string, lanes: ProviderLane[]): string {
  const laneList = lanes.map((lane) => laneAudienceLabel(lane)).join(" + ")
  return `${agentName} (${laneList})`
}

type FailedLane = { lane: ProviderLane; group: { provider: AgentProvider; model: string }; result: Exclude<PingResult, { ok: true }> }

function providerEntryKey(entry: ProviderChainEntry): string {
  return `${entry.provider}\0${entry.model}`
}

export async function findProviderLaneBackup(
  agentName: string,
  config: Pick<AgentConfig, "humanFacing" | "agentFacing" | "providerFallback">,
  lane: ProviderLane,
  failure: Exclude<PingResult, { ok: true }>,
  ping: (provider: AgentProvider, credential: ProviderCredentialRecord, options?: ProviderPingOptions) => Promise<PingResult>,
  pingOptions?: ProviderPingOptions,
  answers = new Map<string, boolean>(),
): Promise<ProviderChainEntry | undefined> {
  // Keep the provider adapters off the CLI's healthy startup path.
  const { fallsBackOn, providerFallbackChain } = await import("../provider-fallback")
  if (!fallsBackOn(failure.classification)) return undefined
  for (const entry of providerFallbackChain(config, lane).slice(1)) {
    const key = providerEntryKey(entry)
    if (!answers.has(key)) {
      const read = await refreshProviderCredentialPool(agentName, { providers: [entry.provider], skipCache: true })
      const record = read.ok ? credentialRecordForLane(read.pool, entry.provider) : undefined
      answers.set(key, record !== undefined
        && (await ping(entry.provider, record, { ...pingOptions, model: entry.model })).ok)
    }
    if (answers.get(key)) return entry
  }
  return undefined
}

/**
 * Which entry of its own chain each failed lane would be answered by, asked in the order a turn tries them. A failure turns
 * don't fall back on (a malformed request, say) has no backup, whatever else would answer.
 */
async function findBackups(
  agentName: string,
  bindings: ProviderBindings,
  fallbacks: ProviderChainEntry[],
  failures: FailedLane[],
  asked: Array<{ group: { provider: AgentProvider; model: string }; result: PingResult }>,
  ping: ProviderPing,
  pingOptions: LiveConfigCheckDeps["providerPingOptions"],
): Promise<Map<ProviderLane, ProviderChainEntry>> {
  const answers = new Map(asked.map(({ group, result }) => [providerEntryKey(group), result.ok]))
  const backups = new Map<ProviderLane, ProviderChainEntry>()
  for (const { lane, result } of failures) {
    const backup = await findProviderLaneBackup(agentName, {
      humanFacing: bindings.outward, agentFacing: bindings.inner, providerFallback: fallbacks,
    }, lane, result, (provider, record, options) => ping(provider, providerCredentialConfig(record), options), pingOptions, answers)
    if (backup) backups.set(lane, backup)
  }
  return backups
}

/**
 * Structural validation only. Live provider credential validation belongs to
 * checkAgentConfigWithProviderHealth(), which reads the agent vault and pings.
 */
export function checkAgentConfig(
  agentName: string,
  bundlesRoot: string,
): ConfigCheckResult {
  const selectionResult = readProviderSelectionForCheck(agentName, bundlesRoot)
  if (!selectionResult.ok) return selectionResult.result
  if (selectionResult.disabled) return { ok: true }
  emitNervesEvent({
    component: "daemon",
    event: "daemon.agent_config_valid",
    message: "agent config validation passed",
    meta: {
      agent: agentName,
      providers: selectedProvidersForBindings(selectionResult.bindings),
      liveProviderCheck: false,
    },
  })
  return { ok: true }
}

export async function checkAgentConfigWithProviderHealth(
  agentName: string,
  bundlesRoot: string,
  deps: LiveConfigCheckDeps = {},
): Promise<ConfigCheckResult> {
  const selectionResult = readProviderSelectionForCheck(agentName, bundlesRoot)
  if (!selectionResult.ok) return selectionResult.result
  if (selectionResult.disabled) return { ok: true }
  const agentRoot = agentRootFor(agentName, bundlesRoot)
  const shouldRecordReadiness = deps.recordReadiness !== false

  deps.onProgress?.(selectedProviderPlan(agentName, selectionResult.bindings))

  const ping = deps.pingProvider ?? ((await import("../provider-ping")).pingProvider as unknown as ProviderPing)
  const fallbacks = deps.tryBackups ? selectionResult.fallbacks : []
  const providers = selectedProvidersForBindings(selectionResult.bindings)
  const poolResult = await refreshProviderCredentialPool(
    agentName,
    {
      ...(deps.onProgress ? { onProgress: mapVaultRefreshProgress(agentName, deps.onProgress) } : {}),
      providers,
      preserveCachedOnFailure: true,
    },
  )

  const pingGroups = new Map<string, {
    provider: AgentProvider
    model: string
    record: ProviderCredentialRecord
    lanes: ProviderLane[]
  }>()
  for (const { lane } of LANES) {
    const binding = selectionResult.bindings[lane]
    if (!poolResult.ok) {
      if (poolResult.reason === "missing") {
        return missingCredentialResult(agentName, lane, binding.provider, binding.model, poolResult.poolPath)
      }
      return invalidPoolResult(agentName, lane, binding.provider, binding.model, {
        ...poolResult,
        reason: poolResult.reason,
      })
    }
    const record = credentialRecordForLane(poolResult.pool, binding.provider)
    if (!record) {
      return missingCredentialResult(agentName, lane, binding.provider, binding.model, poolResult.poolPath)
    }
    const key = `${binding.provider}\0${binding.model}\0${record.revision}`
    const group = pingGroups.get(key)
    if (group) {
      group.lanes.push(lane)
    } else {
      pingGroups.set(key, {
        provider: binding.provider,
        model: binding.model,
        record,
        lanes: [lane],
      })
    }
  }

  const groups = [...pingGroups.values()]
  const pingResults = await Promise.all(groups.map(async (group) => {
    const result = await ping(group.provider, providerCredentialConfig(group.record), {
      model: group.model,
      ...(deps.providerPingOptions ?? {}),
      ...(deps.onProgress
        ? createProviderPingProgressReporter(
            {
              provider: group.provider,
              model: group.model,
              subject: providerPingSubject(agentName, group.lanes),
            },
            deps.onProgress,
          )
        : {}),
    })
    return { group, result }
  }))

  const failures = pingResults.flatMap(({ group, result }) => result.ok ? [] : group.lanes.map((lane) => ({ lane, group, result })))
  const backups = fallbacks.length > 0 && failures.length > 0
    ? await findBackups(agentName, selectionResult.bindings, fallbacks, failures, pingResults, ping, deps.providerPingOptions)
    : null

  let firstFailure: ConfigCheckResult | null = null
  for (const { group, result } of pingResults) {
    if (!result.ok) {
      for (const lane of group.lanes) {
        if (shouldRecordReadiness) {
          recordProviderLaneReadiness({
            agentRoot,
            agentName,
            lane,
            provider: group.provider,
            model: group.model,
            credentialRevision: group.record.revision,
            status: "failed",
            checkedAt: new Date().toISOString(),
            error: result.message,
            attempts: pingAttemptCount(result),
            ...(backups?.get(lane) ? { backup: backups.get(lane) } : {}),
          })
        }
      }
      firstFailure ??= failedPingResult(agentName, group.lanes[0], group.provider, group.model, result)
      continue
    }
    for (const lane of group.lanes) {
      if (shouldRecordReadiness) {
        recordProviderLaneReadiness({
          agentRoot,
          agentName,
          lane,
          provider: group.provider,
          model: group.model,
          credentialRevision: group.record.revision,
          status: "ready",
          checkedAt: new Date().toISOString(),
          attempts: pingAttemptCount(result),
        })
      }
    }
  }

  if (firstFailure) {
    if (!backups) return firstFailure
    const backup = failures.every(({ lane }) => backups.get(lane)) ? backups.get(failures[0].lane) : undefined
    if (backup) return { ...firstFailure, backup }
    const { fallsBackOn } = await import("../provider-fallback")
    return failures.every(({ result }) => fallsBackOn(result.classification)) ? { ...firstFailure, backupsFailed: true } : firstFailure
  }

  emitNervesEvent({
    component: "daemon",
    event: "daemon.agent_config_valid",
    message: "agent config validation passed",
    meta: {
      agent: agentName,
      providers: [...new Set([...pingGroups.values()].map((group) => group.provider))],
      liveProviderCheck: true,
    },
  })
  return { ok: true }
}
