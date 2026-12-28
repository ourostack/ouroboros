import * as crypto from "node:crypto"
import { emitNervesEvent } from "../nerves/runtime"
import { getCredentialStore } from "../repertoire/credential-access"
import { parseVaultJson } from "../repertoire/vault-json"
import { getAgentName, PROVIDER_CREDENTIALS, type AgentProvider } from "./identity"
import {
  cacheProviderCredentialRecords,
  refreshProviderCredentialPool,
  splitProviderCredentialFields,
  upsertProviderCredential,
  type ProviderCredentialProvenanceSource,
  type ProviderCredentialRecord,
} from "./provider-credentials"

export type RuntimeCredentialConfig = Record<string, unknown>

export type RuntimeCredentialConfigReadResult =
  | { ok: true; itemPath: string; config: RuntimeCredentialConfig; revision: string; updatedAt: string }
  | { ok: false; reason: "missing" | "unavailable" | "invalid"; itemPath: string; error: string }

type RuntimeCredentialConfigReadSuccess = Extract<RuntimeCredentialConfigReadResult, { ok: true }>

export interface RefreshRuntimeCredentialConfigOptions {
  preserveCachedOnFailure?: boolean
}

export interface RuntimeCredentialBootstrapMessage {
  type: "ouro.runtimeCredentialBootstrap"
  agentName: string
  runtimeConfig?: RuntimeCredentialConfig
  machineRuntimeConfig?: RuntimeCredentialConfig
  machineId?: string
  providerCredentialRecords?: ProviderCredentialRecord[]
  /** Items the daemon read from the vault and found missing, so the child needn't ask again. */
  absent?: RuntimeCredentialItemKind[]
}

export type RuntimeCredentialItemKind = "runtimeConfig" | "machineRuntimeConfig"
const RUNTIME_CREDENTIAL_ITEM_KINDS: readonly RuntimeCredentialItemKind[] = ["runtimeConfig", "machineRuntimeConfig"]

interface RuntimeCredentialVaultPayload {
  schemaVersion: 1
  kind: "runtime-config"
  updatedAt: string
  config: RuntimeCredentialConfig
}

export const RUNTIME_CONFIG_ITEM_NAME = "runtime/config"
export const MACHINE_RUNTIME_CONFIG_ITEM_PREFIX = "runtime/machines"

let cachedRuntimeConfigs = new Map<string, RuntimeCredentialConfigReadResult>()
let cachedMachineRuntimeConfigs = new Map<string, RuntimeCredentialConfigReadResult>()

function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value)
}

function isCredentialValue(value: unknown): value is string | number {
  return typeof value === "string" || typeof value === "number"
}

function isCredentialRecord(value: unknown): value is Record<string, string | number> {
  if (!isRecord(value)) return false
  return Object.values(value).every(isCredentialValue)
}

function isPresentCredentialValue(value: unknown): value is string | number {
  if (typeof value === "string") return value.trim().length > 0
  return typeof value === "number" && Number.isFinite(value) && value !== 0
}

function hasExactKeys(value: Record<string, unknown>, keys: readonly string[]): boolean {
  return Object.keys(value).sort().join(",") === [...keys].sort().join(",")
}

function isCanonicalTimestamp(value: unknown): value is string {
  if (typeof value !== "string") return false
  try {
    return new Date(value).toISOString() === value
  } catch {
    return false
  }
}

function isProviderCredentialRecord(value: unknown): value is ProviderCredentialRecord {
  if (!isRecord(value)) return false
  if (!hasExactKeys(value, ["provider", "revision", "updatedAt", "credentials", "config", "provenance"])) return false
  if (typeof value.provider !== "string" || !Object.prototype.hasOwnProperty.call(PROVIDER_CREDENTIALS, value.provider)) return false
  if (typeof value.revision !== "string" || !/^vault_[0-9a-f]{16}$/u.test(value.revision)) return false
  if (!isCanonicalTimestamp(value.updatedAt)) return false
  const credentials = value.credentials
  const config = value.config
  if (!isCredentialRecord(credentials)) return false
  if (!isCredentialRecord(config)) return false
  const provider = value.provider as AgentProvider
  const canonicalCredentials = splitProviderCredentialFields(provider, credentials).credentials
  const canonicalConfig = splitProviderCredentialFields(provider, config).config
  const requirements = PROVIDER_CREDENTIALS[provider]
  if (![requirements.required, ...(requirements.alternativeRequired ?? [])].some((fields) => fields.every((field) => (
    isPresentCredentialValue(canonicalCredentials[field]) || isPresentCredentialValue(canonicalConfig[field])
  )))) return false
  const provenance = value.provenance
  if (!isRecord(provenance)) return false
  if (!hasExactKeys(provenance, ["source", "updatedAt"])) return false
  if (provenance.source !== "auth-flow" && provenance.source !== "manual") return false
  if (!isCanonicalTimestamp(provenance.updatedAt) || provenance.updatedAt !== value.updatedAt) return false
  return true
}

function stableJson(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(stableJson).join(",")}]`
  if (isRecord(value)) {
    return `{${Object.keys(value).sort().map((key) => `${JSON.stringify(key)}:${stableJson(value[key])}`).join(",")}}`
  }
  return JSON.stringify(value)
}

function reconcileBootstrapFields(
  base: RuntimeCredentialConfig,
  bootstrap: RuntimeCredentialConfig,
  prefix: string,
): RuntimeCredentialConfig {
  const conflicts: string[] = []
  const merge = (
    current: RuntimeCredentialConfig,
    incoming: RuntimeCredentialConfig,
    pathPrefix: string,
  ): RuntimeCredentialConfig => {
    const next: RuntimeCredentialConfig = { ...current }
    for (const [key, incomingValue] of Object.entries(incoming)) {
      const fieldPath = `${pathPrefix}.${key}`
      if (!Object.prototype.hasOwnProperty.call(current, key)) {
        next[key] = incomingValue
        continue
      }
      const currentValue = current[key]
      if (isRecord(currentValue) && isRecord(incomingValue)) {
        next[key] = merge(currentValue, incomingValue, fieldPath)
      } else if (stableJson(currentValue) !== stableJson(incomingValue)) {
        conflicts.push(fieldPath)
      }
    }
    return next
  }
  const merged = merge(base, bootstrap, prefix)
  if (conflicts.length > 0) {
    throw new Error(`container credential bootstrap conflicts with existing fields: ${conflicts.sort().join(", ")}`)
  }
  return merged
}

function assertBootstrapReadback(
  actual: RuntimeCredentialConfig,
  expected: RuntimeCredentialConfig,
  prefix: string,
): void {
  const failures: string[] = []
  const inspect = (
    current: RuntimeCredentialConfig,
    intended: RuntimeCredentialConfig,
    pathPrefix: string,
  ): void => {
    for (const [key, intendedValue] of Object.entries(intended)) {
      const fieldPath = `${pathPrefix}.${key}`
      if (!Object.prototype.hasOwnProperty.call(current, key)) {
        failures.push(fieldPath)
        continue
      }
      const currentValue = current[key]
      if (isRecord(currentValue) && isRecord(intendedValue)) {
        inspect(currentValue, intendedValue, fieldPath)
      } else if (stableJson(currentValue) !== stableJson(intendedValue)) {
        failures.push(fieldPath)
      }
    }
  }
  inspect(actual, expected, prefix)
  if (failures.length > 0) {
    throw new Error(`container credential bootstrap readback did not contain intended fields: ${failures.sort().join(", ")}`)
  }
}

function runtimeConfigVaultPath(agentName: string, itemName = RUNTIME_CONFIG_ITEM_NAME): string {
  return `vault:${agentName}:${itemName}`
}

export function machineRuntimeConfigItemName(machineId: string): string {
  const normalized = machineId.trim()
  if (!normalized) throw new Error("machineId must be non-empty")
  return `${MACHINE_RUNTIME_CONFIG_ITEM_PREFIX}/${normalized}/config`
}

function runtimeConfigRevision(payload: RuntimeCredentialVaultPayload): string {
  return `runtime_${crypto
    .createHash("sha256")
    .update(stableJson(payload))
    .digest("hex")
    .slice(0, 16)}`
}

function validateRuntimeCredentialPayload(value: unknown): RuntimeCredentialVaultPayload {
  if (!isRecord(value)) throw new Error("runtime credential payload must be an object")
  if (value.schemaVersion !== 1) throw new Error("runtime credential payload schemaVersion must be 1")
  if (value.kind !== "runtime-config") throw new Error("runtime credential payload kind must be runtime-config")
  if (typeof value.updatedAt !== "string" || value.updatedAt.trim().length === 0) {
    throw new Error("runtime credential payload updatedAt must be non-empty")
  }
  if (!isRecord(value.config)) throw new Error("runtime credential payload config must be an object")
  return value as unknown as RuntimeCredentialVaultPayload
}

function resultFromPayload(agentName: string, payload: RuntimeCredentialVaultPayload): RuntimeCredentialConfigReadSuccess {
  return {
    ok: true,
    itemPath: runtimeConfigVaultPath(agentName),
    config: { ...payload.config },
    revision: runtimeConfigRevision(payload),
    updatedAt: payload.updatedAt,
  }
}

function resultFromPayloadForItem(
  agentName: string,
  itemName: string,
  payload: RuntimeCredentialVaultPayload,
): RuntimeCredentialConfigReadSuccess {
  return {
    ok: true,
    itemPath: runtimeConfigVaultPath(agentName, itemName),
    config: { ...payload.config },
    revision: runtimeConfigRevision(payload),
    updatedAt: payload.updatedAt,
  }
}

function missingRuntimeConfig(agentName: string, itemName = RUNTIME_CONFIG_ITEM_NAME): RuntimeCredentialConfigReadResult {
  return {
    ok: false,
    reason: "missing",
    itemPath: runtimeConfigVaultPath(agentName, itemName),
    error: `no runtime credentials stored at ${runtimeConfigVaultPath(agentName, itemName)}`,
  }
}

function cacheResult(agentName: string, result: RuntimeCredentialConfigReadResult): RuntimeCredentialConfigReadResult {
  cachedRuntimeConfigs.set(agentName, result)
  return result
}

function cacheMachineResult(agentName: string, result: RuntimeCredentialConfigReadResult): RuntimeCredentialConfigReadResult {
  cachedMachineRuntimeConfigs.set(agentName, result)
  return result
}

function missingMachineRuntimeConfig(agentName: string): RuntimeCredentialConfigReadResult {
  return {
    ok: false,
    reason: "missing",
    itemPath: `vault:${agentName}:${MACHINE_RUNTIME_CONFIG_ITEM_PREFIX}/<this-machine>/config`,
    error: `no machine runtime credentials loaded for ${agentName}`,
  }
}

export function readRuntimeCredentialConfig(agentName: string = getAgentName()): RuntimeCredentialConfigReadResult {
  return cachedRuntimeConfigs.get(agentName) ?? missingRuntimeConfig(agentName)
}

export function readMachineRuntimeCredentialConfig(agentName: string = getAgentName()): RuntimeCredentialConfigReadResult {
  return cachedMachineRuntimeConfigs.get(agentName) ?? missingMachineRuntimeConfig(agentName)
}

/**
 * True once the vault itself has answered for this item in this process: the
 * item was loaded, or the vault (or the daemon's bootstrap, on the vault's
 * word) said it doesn't exist. False when it was never read or the vault was
 * unreachable, which are the only cases worth another vault round trip.
 */
export function runtimeCredentialConfigSettled(agentName: string, kind: RuntimeCredentialItemKind): boolean {
  const cached = (kind === "runtimeConfig" ? cachedRuntimeConfigs : cachedMachineRuntimeConfigs).get(agentName)
  return !!cached && (cached.ok || cached.reason === "missing")
}

/** The items the vault confirmed missing for this agent, for a child process's bootstrap. */
export function confirmedAbsentRuntimeCredentialItems(agentName: string): RuntimeCredentialItemKind[] {
  return RUNTIME_CREDENTIAL_ITEM_KINDS.filter((kind) => {
    const cached = (kind === "runtimeConfig" ? cachedRuntimeConfigs : cachedMachineRuntimeConfigs).get(agentName)
    return !!cached && !cached.ok && cached.reason === "missing"
  })
}

export function cacheRuntimeCredentialConfig(
  agentName: string,
  config: RuntimeCredentialConfig,
  now: Date = new Date(),
): RuntimeCredentialConfigReadResult {
  const payload: RuntimeCredentialVaultPayload = {
    schemaVersion: 1,
    kind: "runtime-config",
    updatedAt: now.toISOString(),
    config: { ...config },
  }
  return cacheResult(agentName, resultFromPayload(agentName, payload))
}

export function cacheMachineRuntimeCredentialConfig(
  agentName: string,
  config: RuntimeCredentialConfig,
  now: Date = new Date(),
  machineId = "<this-machine>",
): RuntimeCredentialConfigReadResult {
  const payload: RuntimeCredentialVaultPayload = {
    schemaVersion: 1,
    kind: "runtime-config",
    updatedAt: now.toISOString(),
    config: { ...config },
  }
  return cacheMachineResult(agentName, resultFromPayloadForItem(agentName, machineRuntimeConfigItemName(machineId), payload))
}

export function isRuntimeCredentialBootstrapMessage(value: unknown): value is RuntimeCredentialBootstrapMessage {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false
  const record = value as Record<string, unknown>
  if (!Object.keys(record).every((key) => [
    "type",
    "agentName",
    "runtimeConfig",
    "machineRuntimeConfig",
    "machineId",
    "providerCredentialRecords",
    "absent",
  ].includes(key))) return false
  if (record.type !== "ouro.runtimeCredentialBootstrap") return false
  if (typeof record.agentName !== "string" || record.agentName.trim().length === 0) return false
  if (
    record.runtimeConfig !== undefined
    && (!isRecord(record.runtimeConfig) || Object.keys(record.runtimeConfig).length === 0)
  ) return false
  if (
    record.machineRuntimeConfig !== undefined
    && (!isRecord(record.machineRuntimeConfig) || Object.keys(record.machineRuntimeConfig).length === 0)
  ) return false
  if (record.machineId !== undefined && (typeof record.machineId !== "string" || record.machineId.trim().length === 0)) return false
  if (
    record.providerCredentialRecords !== undefined
    && (
      !Array.isArray(record.providerCredentialRecords)
      || record.providerCredentialRecords.length === 0
      || !record.providerCredentialRecords.every(isProviderCredentialRecord)
    )
  ) return false
  if (Array.isArray(record.providerCredentialRecords)) {
    const providers = record.providerCredentialRecords.map((providerRecord) => providerRecord.provider)
    if (new Set(providers).size !== providers.length) return false
  }
  if (record.absent !== undefined) {
    if (!Array.isArray(record.absent) || record.absent.length === 0) return false
    if (!record.absent.every((kind) => RUNTIME_CREDENTIAL_ITEM_KINDS.includes(kind as RuntimeCredentialItemKind))) return false
    if (new Set(record.absent).size !== record.absent.length) return false
    if (record.absent.some((kind) => record[kind as RuntimeCredentialItemKind] !== undefined)) return false
  }
  if (
    record.runtimeConfig === undefined
    && record.machineRuntimeConfig === undefined
    && (!Array.isArray(record.providerCredentialRecords) || record.providerCredentialRecords.length === 0)
    && record.absent === undefined
  ) return false
  return true
}

export function applyRuntimeCredentialBootstrapMessage(message: unknown): boolean {
  if (!isRuntimeCredentialBootstrapMessage(message)) return false
  const agentName = message.agentName.trim()
  const now = new Date()
  if (message.runtimeConfig) {
    cacheRuntimeCredentialConfig(agentName, message.runtimeConfig, now)
  }
  if (message.machineRuntimeConfig) {
    cacheMachineRuntimeCredentialConfig(agentName, message.machineRuntimeConfig, now, message.machineId ?? "<this-machine>")
  }
  if (message.providerCredentialRecords && message.providerCredentialRecords.length > 0) {
    cacheProviderCredentialRecords(agentName, message.providerCredentialRecords, now)
  }
  const absent = message.absent ?? []
  if (absent.includes("runtimeConfig")) cacheResult(agentName, missingRuntimeConfig(agentName))
  if (absent.includes("machineRuntimeConfig")) {
    cacheMachineResult(agentName, missingRuntimeConfig(agentName, machineRuntimeConfigItemName(message.machineId ?? "<this-machine>")))
  }
  emitNervesEvent({
    component: "config/identity",
    event: "config.runtime_credentials_bootstrapped",
    message: "loaded runtime credentials from daemon bootstrap",
    meta: {
      agentName,
      runtimeConfig: !!message.runtimeConfig,
      machineRuntimeConfig: !!message.machineRuntimeConfig,
      providerCredentialRecords: message.providerCredentialRecords?.length ?? 0,
      absent,
    },
  })
  return true
}

export async function persistRuntimeCredentialBootstrapMessage(
  message: unknown,
  options: { machineId: string; now?: Date },
): Promise<boolean> {
  if (!isRuntimeCredentialBootstrapMessage(message)) return false
  const agentName = message.agentName.trim()
  const now = options.now ?? new Date()
  if (message.machineId !== undefined && message.machineId.trim() !== options.machineId.trim()) {
    throw new Error("container credential bootstrap machineId does not match this machine")
  }

  let runtimePlan: RuntimeCredentialConfig | null = null
  let machinePlan: RuntimeCredentialConfig | null = null
  let expectedRuntime: RuntimeCredentialConfig | null = null
  let expectedMachine: RuntimeCredentialConfig | null = null
  const providerPlans: Array<{
    provider: AgentProvider
    credentials: Record<string, string | number>
    config: Record<string, string | number>
    provenanceSource: ProviderCredentialProvenanceSource
  }> = []
  const expectedProviders = new Map<AgentProvider, {
    credentials: Record<string, string | number>
    config: Record<string, string | number>
  }>()

  if (message.runtimeConfig) {
    const current = await refreshRuntimeCredentialConfig(agentName)
    if (!current.ok && current.reason !== "missing") {
      throw new Error(`cannot reconcile runtimeConfig at ${current.itemPath}: ${current.error}`)
    }
    const base = current.ok ? current.config : {}
    const merged = reconcileBootstrapFields(base, message.runtimeConfig, "runtimeConfig")
    expectedRuntime = merged
    if (stableJson(merged) !== stableJson(base)) runtimePlan = merged
  }
  if (message.machineRuntimeConfig) {
    const machineId = message.machineId ?? options.machineId
    const current = await refreshMachineRuntimeCredentialConfig(agentName, machineId)
    if (!current.ok && current.reason !== "missing") {
      throw new Error(`cannot reconcile machineRuntimeConfig at ${current.itemPath}: ${current.error}`)
    }
    const base = current.ok ? current.config : {}
    const merged = reconcileBootstrapFields(base, message.machineRuntimeConfig, "machineRuntimeConfig")
    expectedMachine = merged
    if (stableJson(merged) !== stableJson(base)) machinePlan = merged
  }
  for (const record of message.providerCredentialRecords ?? []) {
    const current = await refreshProviderCredentialPool(agentName, { providers: [record.provider], skipCache: true })
    if (!current.ok && current.reason !== "missing") {
      throw new Error(`cannot reconcile providerCredentialRecords.${record.provider} at ${current.poolPath}: ${current.error}`)
    }
    const existing = current.ok ? current.pool.providers[record.provider] : undefined
    const credentials = reconcileBootstrapFields(
      existing?.credentials ?? {},
      record.credentials,
      `providerCredentialRecords.${record.provider}.credentials`,
    ) as Record<string, string | number>
    const config = reconcileBootstrapFields(
      existing?.config ?? {},
      record.config,
      `providerCredentialRecords.${record.provider}.config`,
    ) as Record<string, string | number>
    expectedProviders.set(record.provider, { credentials, config })
    if (!existing || stableJson(credentials) !== stableJson(existing.credentials) || stableJson(config) !== stableJson(existing.config)) {
      providerPlans.push({
        provider: record.provider,
        credentials,
        config,
        provenanceSource: existing?.provenance.source ?? record.provenance.source,
      })
    }
  }

  if (runtimePlan) await upsertRuntimeCredentialConfig(agentName, runtimePlan, now)
  if (machinePlan) {
    await upsertMachineRuntimeCredentialConfig(agentName, message.machineId ?? options.machineId, machinePlan, now)
  }
  for (const plan of providerPlans) {
    await upsertProviderCredential({
      agentName,
      provider: plan.provider,
      credentials: plan.credentials,
      config: plan.config,
      provenance: { source: plan.provenanceSource },
      now,
    })
  }

  if (message.runtimeConfig) {
    const refreshed = await refreshRuntimeCredentialConfig(agentName)
    if (!refreshed.ok) throw new Error(`cannot read back runtimeConfig at ${refreshed.itemPath}: ${refreshed.error}`)
    assertBootstrapReadback(refreshed.config, expectedRuntime!, "runtimeConfig")
  }
  if (message.machineRuntimeConfig) {
    const refreshed = await refreshMachineRuntimeCredentialConfig(agentName, message.machineId ?? options.machineId)
    if (!refreshed.ok) throw new Error(`cannot read back machineRuntimeConfig at ${refreshed.itemPath}: ${refreshed.error}`)
    assertBootstrapReadback(refreshed.config, expectedMachine!, "machineRuntimeConfig")
  }
  if ((message.providerCredentialRecords?.length ?? 0) > 0) {
    const refreshed = await refreshProviderCredentialPool(agentName)
    if (!refreshed.ok) throw new Error(`cannot read back providerCredentialRecords at ${refreshed.poolPath}: ${refreshed.error}`)
    for (const [provider, expected] of expectedProviders) {
      const record = refreshed.pool.providers[provider]
      if (!record) {
        throw new Error(`container credential bootstrap readback did not contain intended fields: providerCredentialRecords.${provider}`)
      }
      assertBootstrapReadback(record.credentials, expected.credentials, `providerCredentialRecords.${provider}.credentials`)
      assertBootstrapReadback(record.config, expected.config, `providerCredentialRecords.${provider}.config`)
    }
  }
  emitNervesEvent({
    component: "config/identity",
    event: "config.runtime_credentials_bootstrap_persisted",
    message: "persisted container credential bootstrap in the agent vault",
    meta: {
      agentName,
      runtimeConfig: !!message.runtimeConfig,
      machineRuntimeConfig: !!message.machineRuntimeConfig,
      providerCredentialRecords: message.providerCredentialRecords?.length ?? 0,
    },
  })
  return true
}

export function waitForRuntimeCredentialBootstrap(
  agentName: string,
  options: { timeoutMs?: number } = {},
): Promise<boolean> {
  const timeoutMs = options.timeoutMs ?? 1_500
  return new Promise((resolve) => {
    let settled = false
    let timer: ReturnType<typeof setTimeout> | null = null

    const finish = (value: boolean): void => {
      /* v8 ignore next -- defensive: listener cleanup and timer cleanup prevent double settlement @preserve */
      if (settled) return
      settled = true
      /* v8 ignore next -- defensive: timer is assigned immediately after listener registration @preserve */
      if (timer) clearTimeout(timer)
      process.off?.("message", onMessage)
      resolve(value)
    }

    const onMessage = (message: unknown): void => {
      if (!isRuntimeCredentialBootstrapMessage(message)) return
      if (message.agentName.trim() !== agentName.trim()) return
      finish(applyRuntimeCredentialBootstrapMessage(message))
    }

    process.on?.("message", onMessage)
    timer = setTimeout(() => finish(false), timeoutMs)
  })
}

async function refreshRuntimeCredentialConfigItem(
  agentName: string,
  itemName: string,
  cache: (agentName: string, result: RuntimeCredentialConfigReadResult) => RuntimeCredentialConfigReadResult,
  options: RefreshRuntimeCredentialConfigOptions = {},
): Promise<RuntimeCredentialConfigReadResult> {
  try {
    const store = getCredentialStore(agentName)
    const raw = await store.getRawSecret(itemName, "password")
    const payload = validateRuntimeCredentialPayload(parseVaultJson(raw, itemName))
    const result = resultFromPayloadForItem(agentName, itemName, payload)
    emitNervesEvent({
      component: "config/identity",
      event: "config.runtime_credentials_loaded",
      message: "loaded runtime credentials from vault",
      meta: { agentName, itemPath: result.itemPath, revision: result.revision },
    })
    return cache(agentName, result)
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error)
    const existing = cache === cacheMachineResult
      ? cachedMachineRuntimeConfigs.get(agentName)
      : cachedRuntimeConfigs.get(agentName)
    const reason = message.includes(`no credential found for domain "${itemName}"`)
      ? "missing"
      : message.includes("runtime credential payload")
        ? "invalid"
        : "unavailable"
    const result: RuntimeCredentialConfigReadResult = {
      ok: false,
      reason,
      itemPath: runtimeConfigVaultPath(agentName, itemName),
      error: reason === "missing" ? `no runtime credentials stored at ${runtimeConfigVaultPath(agentName, itemName)}` : message,
    }
    emitNervesEvent({
      level: reason === "missing" ? "warn" : "error",
      component: "config/identity",
      event: "config.runtime_credentials_unavailable",
      message: "runtime credentials unavailable",
      meta: { agentName, reason, itemPath: result.itemPath },
    })
    if (options.preserveCachedOnFailure && existing?.ok) return existing
    return cache(agentName, result)
  }
}

export async function refreshRuntimeCredentialConfig(
  agentName: string,
  options: RefreshRuntimeCredentialConfigOptions = {},
): Promise<RuntimeCredentialConfigReadResult> {
  return refreshRuntimeCredentialConfigItem(agentName, RUNTIME_CONFIG_ITEM_NAME, cacheResult, options)
}

export async function refreshMachineRuntimeCredentialConfig(
  agentName: string,
  machineId: string,
  options: RefreshRuntimeCredentialConfigOptions = {},
): Promise<RuntimeCredentialConfigReadResult> {
  return refreshRuntimeCredentialConfigItem(agentName, machineRuntimeConfigItemName(machineId), cacheMachineResult, options)
}

function mergeRuntimeCredentialConfigObjects(base: RuntimeCredentialConfig, patch: RuntimeCredentialConfig): RuntimeCredentialConfig {
  const next: RuntimeCredentialConfig = { ...base }
  for (const key of Object.keys(patch)) {
    const baseValue = next[key]
    const patchValue = patch[key]
    next[key] = isRecord(baseValue) && isRecord(patchValue)
      ? mergeRuntimeCredentialConfigObjects(baseValue, patchValue)
      : patchValue
  }
  return next
}

export async function mergeRuntimeCredentialConfig(
  agentName: string,
  patch: RuntimeCredentialConfig,
  now: Date = new Date(),
): Promise<RuntimeCredentialConfigReadSuccess> {
  const current = await refreshRuntimeCredentialConfig(agentName)
  if (!current.ok && current.reason !== "missing") {
    throw new Error(`cannot merge runtime config at ${current.itemPath}: ${current.error}`)
  }
  const base = current.ok ? current.config : {}
  return upsertRuntimeCredentialConfig(agentName, mergeRuntimeCredentialConfigObjects(base, patch), now)
}

export async function upsertRuntimeCredentialConfig(
  agentName: string,
  config: RuntimeCredentialConfig,
  now: Date = new Date(),
): Promise<RuntimeCredentialConfigReadSuccess> {
  const payload: RuntimeCredentialVaultPayload = {
    schemaVersion: 1,
    kind: "runtime-config",
    updatedAt: now.toISOString(),
    config: { ...config },
  }
  const store = getCredentialStore(agentName)
  await store.store(RUNTIME_CONFIG_ITEM_NAME, {
    username: "runtime/config",
    password: JSON.stringify(payload),
    notes: "Ouro runtime credentials for senses and integrations. Provider credentials live in providers/* items.",
  })
  const result = resultFromPayload(agentName, payload)
  emitNervesEvent({
    component: "config/identity",
    event: "config.runtime_credentials_upserted",
    message: "upserted runtime credential config in vault",
    meta: { agentName, itemPath: result.itemPath, revision: result.revision },
  })
  cacheResult(agentName, result)
  return result
}

export async function upsertMachineRuntimeCredentialConfig(
  agentName: string,
  machineId: string,
  config: RuntimeCredentialConfig,
  now: Date = new Date(),
): Promise<RuntimeCredentialConfigReadSuccess> {
  const payload: RuntimeCredentialVaultPayload = {
    schemaVersion: 1,
    kind: "runtime-config",
    updatedAt: now.toISOString(),
    config: { ...config },
  }
  const itemName = machineRuntimeConfigItemName(machineId)
  const store = getCredentialStore(agentName)
  await store.store(itemName, {
    username: itemName,
    password: JSON.stringify(payload),
    notes: "Ouro machine-local runtime credentials for senses attached to one machine. Portable runtime credentials live in runtime/config.",
  })
  const result = resultFromPayloadForItem(agentName, itemName, payload)
  emitNervesEvent({
    component: "config/identity",
    event: "config.runtime_credentials_upserted",
    message: "upserted machine runtime credential config in vault",
    meta: { agentName, itemPath: result.itemPath, revision: result.revision },
  })
  cacheMachineResult(agentName, result)
  return result
}

// Partial machine-runtime writers must use this helper, not raw upsert: one
// machine item carries multiple local attachments such as A2A, BlueBubbles, and Voice.
export async function mergeMachineRuntimeCredentialConfig(
  agentName: string,
  machineId: string,
  patch: RuntimeCredentialConfig,
  now: Date = new Date(),
): Promise<RuntimeCredentialConfigReadSuccess> {
  const current = await refreshMachineRuntimeCredentialConfig(agentName, machineId)
  if (!current.ok && current.reason !== "missing") {
    throw new Error(`cannot merge machine runtime config at ${current.itemPath}: ${current.error}`)
  }
  const base = current.ok ? current.config : {}
  return upsertMachineRuntimeCredentialConfig(agentName, machineId, mergeRuntimeCredentialConfigObjects(base, patch), now)
}

export function resetRuntimeCredentialConfigCache(): void {
  cachedRuntimeConfigs = new Map()
  cachedMachineRuntimeConfigs = new Map()
}
