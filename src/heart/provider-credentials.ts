import * as crypto from "node:crypto"
import * as os from "node:os"
import { emitNervesEvent } from "../nerves/runtime"
import { getCredentialStore } from "../repertoire/credential-access"
import type { AgentProvider } from "./identity"

export type ProviderCredentialProvenanceSource = "auth-flow" | "manual"

export interface ProviderCredentialProvenance {
  source: ProviderCredentialProvenanceSource
  updatedAt: string
}

export interface ProviderCredentialRecord {
  provider: AgentProvider
  revision: string
  updatedAt: string
  credentials: Record<string, string | number>
  config: Record<string, string | number>
  provenance: ProviderCredentialProvenance
}

export interface ProviderCredentialPool {
  schemaVersion: 1
  updatedAt: string
  providers: Partial<Record<AgentProvider, ProviderCredentialRecord>>
}

export type ProviderCredentialPoolReadResult =
  | { ok: true; poolPath: string; pool: ProviderCredentialPool }
  | { ok: false; reason: "missing" | "unavailable" | "invalid"; poolPath: string; error: string }

export type ProviderCredentialRecordReadResult =
  | { ok: true; poolPath: string; record: ProviderCredentialRecord }
  | { ok: false; reason: "missing" | "unavailable" | "invalid"; poolPath: string; error: string }

export interface ProviderCredentialInput {
  provider: AgentProvider
  credentials: Record<string, string | number>
  config: Record<string, string | number>
  provenance: {
    source: ProviderCredentialProvenanceSource
  }
}

export interface ProviderCredentialUpsertInput extends ProviderCredentialInput {
  agentName: string
  now?: Date
  onProgress?: (message: string) => void
}

export interface ProviderCredentialRuntimeRecordInput extends ProviderCredentialInput {
  now?: Date
}

export interface ProviderCredentialPoolSummary {
  providers: Array<{
    provider: AgentProvider
    revision: string
    source: ProviderCredentialProvenanceSource
    updatedAt: string
    credentialFields: string[]
    configFields: string[]
  }>
}

export interface RefreshProviderCredentialPoolOptions {
  preserveCachedOnFailure?: boolean
  onProgress?: (message: string) => void
  providers?: AgentProvider[]
  skipCache?: boolean
}

interface ProviderCredentialVaultPayload {
  schemaVersion: 1
  kind: "provider-credential"
  provider: AgentProvider
  updatedAt: string
  credentials: Record<string, string | number>
  config: Record<string, string | number>
  provenance: {
    source: ProviderCredentialProvenanceSource
    updatedAt: string
  }
}

const VALID_PROVIDERS: AgentProvider[] = ["azure", "minimax", "anthropic", "openai-codex", "github-copilot", "openai-compatible", "openai-compatible-gemini"]
const VALID_PROVENANCE_SOURCES: ProviderCredentialProvenanceSource[] = ["auth-flow", "manual"]
const VAULT_ITEM_PREFIX = "providers/"
export const PROVIDER_CREDENTIAL_POOL_NOT_LOADED_ERROR = "provider credentials have not been loaded from vault"

const PROVIDER_FIELD_SPLITS: Record<AgentProvider, { credentials: string[]; config: string[] }> = {
  anthropic: {
    credentials: ["setupToken", "refreshToken", "expiresAt", "apiKey"],
    config: ["baseUrl"],
  },
  "openai-codex": {
    // v1 signs in to ChatGPT; ouro-v2 uses an API key. One record keeps both.
    credentials: ["oauthAccessToken", "refreshToken", "expiresAt", "apiKey"],
    config: [],
  },
  azure: {
    credentials: ["apiKey"],
    config: ["endpoint", "deployment", "apiVersion", "managedIdentityClientId"],
  },
  minimax: {
    credentials: ["apiKey"],
    config: [],
  },
  "github-copilot": {
    credentials: ["githubToken", "accountPool", "fleetGistToken"],
    config: ["baseUrl", "fleetGistId", "fleetMachine"],
  },
  "openai-compatible": {
    credentials: ["apiKey"],
    config: ["baseUrl"],
  },
  "openai-compatible-gemini": {
    credentials: ["apiKey"],
    config: ["baseUrl"],
  },
}

let cachedPools = new Map<string, ProviderCredentialPoolReadResult>()

function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value)
}

function isAgentProvider(value: string): value is AgentProvider {
  return (VALID_PROVIDERS as string[]).includes(value)
}

function isProvenanceSource(value: unknown): value is ProviderCredentialProvenanceSource {
  return typeof value === "string" && (VALID_PROVENANCE_SOURCES as string[]).includes(value)
}

function isCredentialValue(value: unknown): value is string | number {
  return typeof value === "string" || typeof value === "number"
}

function isPresentCredentialValue(value: unknown): value is string | number {
  if (!isCredentialValue(value)) return false
  if (typeof value === "string") return value.trim().length > 0
  return Number.isFinite(value) && value !== 0
}

function isMissingProviderCredentialError(message: string, itemName: string): boolean {
  const normalized = message.toLowerCase()
  return normalized.includes(itemName.toLowerCase())
    && (normalized.includes("no credential found") || normalized.includes("missing") || normalized.includes("not found"))
}

function copyKnownFields(
  source: Record<string, unknown>,
  fields: string[],
): Record<string, string | number> {
  const result: Record<string, string | number> = {}
  for (const field of fields) {
    const value = source[field]
    if (isPresentCredentialValue(value)) {
      result[field] = value
    }
  }
  return result
}

export function splitProviderCredentialFields(
  provider: AgentProvider,
  rawConfig: Record<string, unknown>,
): { credentials: Record<string, string | number>; config: Record<string, string | number> } {
  const fields = PROVIDER_FIELD_SPLITS[provider]
  return {
    credentials: copyKnownFields(rawConfig, fields.credentials),
    config: copyKnownFields(rawConfig, fields.config),
  }
}

export function providerCredentialsVaultPath(agentName: string): string {
  return `vault:${agentName}:${VAULT_ITEM_PREFIX}*`
}

export function providerCredentialItemName(provider: AgentProvider): string {
  return `${VAULT_ITEM_PREFIX}${provider}`
}

export function providerCredentialMachineHomeDir(homeDir?: string): string {
  return homeDir ?? os.homedir()
}

function stableJson(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(stableJson).join(",")}]`
  if (isRecord(value)) {
    return `{${Object.keys(value).sort().map((key) => `${JSON.stringify(key)}:${stableJson(value[key])}`).join(",")}}`
  }
  return JSON.stringify(value)
}

function makeRevision(payload: ProviderCredentialVaultPayload): string {
  const hash = crypto
    .createHash("sha256")
    .update(stableJson({
      provider: payload.provider,
      credentials: payload.credentials,
      config: payload.config,
      provenance: payload.provenance,
      updatedAt: payload.updatedAt,
    }))
    .digest("hex")
    .slice(0, 16)
  return `vault_${hash}`
}

function validateProviderCredentialPayload(value: unknown, expectedProvider?: AgentProvider): ProviderCredentialVaultPayload {
  if (!isRecord(value)) throw new Error("provider credential payload must be an object")
  if (value.schemaVersion !== 1) throw new Error("provider credential payload schemaVersion must be 1")
  if (value.kind !== "provider-credential") throw new Error("provider credential payload kind must be provider-credential")
  if (typeof value.provider !== "string" || !isAgentProvider(value.provider)) {
    throw new Error("provider credential payload provider must be valid")
  }
  if (expectedProvider && value.provider !== expectedProvider) {
    throw new Error(`provider credential payload provider must be ${expectedProvider}`)
  }
  if (typeof value.updatedAt !== "string" || value.updatedAt.length === 0) {
    throw new Error("provider credential payload updatedAt must be non-empty")
  }
  if (!isRecord(value.credentials)) throw new Error("provider credential payload credentials must be an object")
  if (!isRecord(value.config)) throw new Error("provider credential payload config must be an object")
  for (const [field, fieldValue] of Object.entries(value.credentials)) {
    if (!isCredentialValue(fieldValue)) throw new Error(`credentials.${field} must be a string or number`)
  }
  for (const [field, fieldValue] of Object.entries(value.config)) {
    if (!isCredentialValue(fieldValue)) throw new Error(`config.${field} must be a string or number`)
  }
  if (!isRecord(value.provenance)) throw new Error("provider credential payload provenance must be an object")
  if (!isProvenanceSource(value.provenance.source)) {
    throw new Error("provider credential payload provenance.source must be auth-flow or manual")
  }
  if (typeof value.provenance.updatedAt !== "string" || value.provenance.updatedAt.length === 0) {
    throw new Error("provider credential payload provenance.updatedAt must be non-empty")
  }
  return value as unknown as ProviderCredentialVaultPayload
}

/** A vault item's text, parsed. `JSON.parse` quotes what it can't read, so its own error could give the start of a secret away. */
export function parseVaultJson(raw: string, item: string): unknown {
  try {
    return JSON.parse(raw) as unknown
  } catch {
    emitNervesEvent({ level: "error", component: "config/identity", event: "config.vault_item_not_json", message: "a vault item is not valid JSON", meta: { item } })
    throw new Error(`vault item ${item} is not valid JSON`)
  }
}

function recordFromPayload(payload: ProviderCredentialVaultPayload): ProviderCredentialRecord {
  return {
    provider: payload.provider,
    revision: makeRevision(payload),
    updatedAt: payload.updatedAt,
    credentials: { ...payload.credentials },
    config: { ...payload.config },
    provenance: { ...payload.provenance },
  }
}

export function parseProviderCredentialRecord(raw: string, provider: AgentProvider): ProviderCredentialRecord {
  return recordFromPayload(validateProviderCredentialPayload(parseVaultJson(raw, providerCredentialItemName(provider)), provider))
}

function missingPool(agentName: string, error = PROVIDER_CREDENTIAL_POOL_NOT_LOADED_ERROR): ProviderCredentialPoolReadResult {
  return {
    ok: false,
    reason: "missing",
    poolPath: providerCredentialsVaultPath(agentName),
    error,
  }
}

export function isProviderCredentialPoolNotLoaded(result: ProviderCredentialPoolReadResult): boolean {
  return !result.ok
    && result.reason === "missing"
    && result.error === PROVIDER_CREDENTIAL_POOL_NOT_LOADED_ERROR
}

function cacheResult(
  agentName: string,
  result: ProviderCredentialPoolReadResult,
  invalidatedProviders?: readonly AgentProvider[],
): ProviderCredentialPoolReadResult {
  const cached = cachedPools.get(agentName)
  if (!result.ok && invalidatedProviders && cached?.ok) {
    const providers = { ...cached.pool.providers }
    for (const provider of invalidatedProviders) delete providers[provider]
    cachedPools.set(agentName, { ...cached, pool: { ...cached.pool, providers } })
  } else {
    cachedPools.set(agentName, result)
  }
  return result
}

function selectedProviders(providers?: AgentProvider[]): AgentProvider[] {
  if (!providers || providers.length === 0) return [...VALID_PROVIDERS]
  return [...new Set(providers)]
}

function resultForProvider(
  poolResult: ProviderCredentialPoolReadResult,
  provider: AgentProvider,
): ProviderCredentialRecordReadResult {
  if (!poolResult.ok) return poolResult
  const record = poolResult.pool.providers[provider]
  if (!record) {
    return {
      ok: false,
      reason: "missing",
      poolPath: poolResult.poolPath,
      error: `${provider} credentials are missing from ${poolResult.poolPath}`,
    }
  }
  return { ok: true, poolPath: poolResult.poolPath, record }
}

export function readProviderCredentialPool(agentName: string): ProviderCredentialPoolReadResult {
  return cachedPools.get(agentName) ?? missingPool(agentName)
}

export async function refreshProviderCredentialPool(
  agentName: string,
  options: RefreshProviderCredentialPoolOptions = {},
): Promise<ProviderCredentialPoolReadResult> {
  const providersToRead = selectedProviders(options.providers)
  const requiresAllSelectedProviders = !!options.providers && options.providers.length > 0
  try {
    const store = getCredentialStore(agentName)
    options.onProgress?.(`reading vault items for ${agentName}...`)
    const providers: Partial<Record<AgentProvider, ProviderCredentialRecord>> = {}
    let updatedAt = new Date(0).toISOString()

    for (const provider of providersToRead) {
      const itemName = providerCredentialItemName(provider)
      options.onProgress?.(`reading ${provider} credentials...`)
      let raw: string
      try {
        raw = await store.getRawSecret(itemName, "password")
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error)
        if (isMissingProviderCredentialError(message, itemName)) continue
        throw error
      }
      const record = parseProviderCredentialRecord(raw, provider)
      providers[provider] = record
      if (record.updatedAt > updatedAt) updatedAt = record.updatedAt
    }

    options.onProgress?.("parsing provider credentials...")
    const missingRequestedProviders = requiresAllSelectedProviders
      ? providersToRead.filter((provider) => !providers[provider])
      : []
    if (missingRequestedProviders.length > 0) {
      const cached = cachedPools.get(agentName)
      const result: ProviderCredentialPoolReadResult = {
        ok: false,
        reason: "missing",
        poolPath: providerCredentialsVaultPath(agentName),
        error: `requested provider credentials missing from ${providerCredentialsVaultPath(agentName)}: ${missingRequestedProviders.join(", ")}`,
      }
      if (options.preserveCachedOnFailure && cached?.ok) return cached
      return options.skipCache ? result : cacheResult(agentName, result, providersToRead)
    }
    const cached = cachedPools.get(agentName)
    const existing = !options.skipCache && requiresAllSelectedProviders && cached?.ok ? cached.pool : undefined
    const pool: ProviderCredentialPool = {
      schemaVersion: 1,
      updatedAt: existing && existing.updatedAt > updatedAt ? existing.updatedAt : updatedAt,
      providers: { ...existing?.providers, ...providers },
    }
    emitNervesEvent({
      component: "config/identity",
      event: "config.provider_credentials_loaded",
      message: "loaded provider credentials from vault",
      meta: {
        agentName,
        providerCount: Object.keys(providers).length,
        requestedProviderCount: providersToRead.length,
        cacheSkipped: options.skipCache === true,
      },
    })
    const result: ProviderCredentialPoolReadResult = {
      ok: true,
      poolPath: providerCredentialsVaultPath(agentName),
      pool,
    }
    return options.skipCache ? result : cacheResult(agentName, result)
  } catch (error) {
    const cached = cachedPools.get(agentName)
    const result: ProviderCredentialPoolReadResult = {
      ok: false,
      reason: "unavailable",
      poolPath: providerCredentialsVaultPath(agentName),
      error: error instanceof Error ? error.message : String(error),
    }
    emitNervesEvent({
      level: "error",
      component: "config/identity",
      event: "config.provider_credentials_unavailable",
      message: "provider credentials unavailable",
      meta: { agentName, reason: result.reason, poolPath: result.poolPath },
    })
    if (options.preserveCachedOnFailure && cached?.ok) return cached
    return options.skipCache ? result : cacheResult(agentName, result, requiresAllSelectedProviders ? providersToRead : undefined)
  }
}

export function createProviderCredentialRecord(input: ProviderCredentialRuntimeRecordInput): ProviderCredentialRecord {
  const updatedAt = (input.now ?? new Date()).toISOString()
  const payload: ProviderCredentialVaultPayload = {
    schemaVersion: 1,
    kind: "provider-credential",
    provider: input.provider,
    updatedAt,
    credentials: { ...input.credentials },
    config: { ...input.config },
    provenance: {
      source: input.provenance.source,
      updatedAt,
    },
  }
  return recordFromPayload(payload)
}

export function cacheProviderCredentialRecords(
  agentName: string,
  records: ProviderCredentialRecord[],
  now: Date = new Date(),
): ProviderCredentialPoolReadResult {
  const providers: Partial<Record<AgentProvider, ProviderCredentialRecord>> = {}
  let updatedAt = now.toISOString()
  for (const record of records) {
    providers[record.provider] = record
    if (record.updatedAt > updatedAt) updatedAt = record.updatedAt
  }
  const pool: ProviderCredentialPool = {
    schemaVersion: 1,
    updatedAt,
    providers,
  }
  return cacheResult(agentName, { ok: true, poolPath: providerCredentialsVaultPath(agentName), pool })
}

export function readCachedProviderCredentialRecord(
  agentName: string,
  provider: AgentProvider,
): ProviderCredentialRecordReadResult {
  return resultForProvider(readProviderCredentialPool(agentName), provider)
}

export async function readProviderCredentialRecord(
  agentName: string,
  provider: AgentProvider,
  options: { refreshIfMissing?: boolean } = {},
): Promise<ProviderCredentialRecordReadResult> {
  const cached = readCachedProviderCredentialRecord(agentName, provider)
  if (cached.ok || options.refreshIfMissing === false) return cached
  return resultForProvider(await refreshProviderCredentialPool(agentName, { providers: [provider] }), provider)
}

/**
 * An openai-codex record holds two credentials: v1's ChatGPT sign-in and the API key ouro-v2 uses. Saving one keeps the
 * other as the vault holds it at that moment, since a second process may have saved, changed or removed it.
 */
function keepOtherOpenAICredential(payload: ProviderCredentialVaultPayload, held: string): ProviderCredentialVaultPayload {
  let record: ProviderCredentialRecord
  try {
    record = parseProviderCredentialRecord(held, "openai-codex")
  } catch {
    // The parser's message can quote the record, which is secret.
    throw new Error("the openai-codex record in the vault could not be read, so nothing was saved over it")
  }
  const { apiKey, ...signIn } = record.credentials
  return {
    ...payload,
    credentials: {
      ...(payload.credentials.oauthAccessToken ? {} : signIn),
      ...(apiKey ? { apiKey } : {}),
      ...payload.credentials,
    },
  }
}

export async function upsertProviderCredential(input: ProviderCredentialUpsertInput): Promise<ProviderCredentialRecord> {
  const updatedAt = (input.now ?? new Date()).toISOString()
  const payload: ProviderCredentialVaultPayload = {
    schemaVersion: 1,
    kind: "provider-credential",
    provider: input.provider,
    updatedAt,
    credentials: { ...input.credentials },
    config: { ...input.config },
    provenance: {
      source: input.provenance.source,
      updatedAt,
    },
  }
  let saved = payload
  input.onProgress?.(`opening ${input.agentName}'s vault session...`)
  const store = getCredentialStore(input.agentName)
  input.onProgress?.(`storing ${input.provider} credentials in ${input.agentName}'s vault...`)
  await store.store(providerCredentialItemName(input.provider), {
    username: input.provider,
    password: JSON.stringify(payload),
    notes: "Ouro provider credentials. The vault item password is a versioned JSON payload.",
    ...(input.provider === "openai-codex" ? {
      combine: (held: string) => {
        saved = keepOtherOpenAICredential(payload, held)
        return JSON.stringify(saved)
      },
    } : {}),
  })
  const record = recordFromPayload(saved)
  input.onProgress?.(`refreshing in-memory provider credential pool from ${input.agentName}'s vault...`)
  const refreshResult = await refreshProviderCredentialPool(input.agentName, {
    providers: [input.provider],
    onProgress: input.onProgress,
  })
  if (!refreshResult.ok) {
    throw Object.assign(new Error(
      `credential stored in vault, but the in-memory provider credential pool could not be refreshed: ${refreshResult.error}. ` +
      `Run 'ouro provider refresh --agent ${input.agentName}' after fixing vault access, then run 'ouro auth verify --agent ${input.agentName}'.`,
    ), { stored: true })
  }
  emitNervesEvent({
    component: "config/identity",
    event: "config.provider_credential_upserted",
    message: "upserted provider credential record in vault",
    meta: { agentName: input.agentName, provider: input.provider, revision: record.revision, source: record.provenance.source },
  })
  return record
}

export function redactProviderCredentialPool(pool: ProviderCredentialPool): ProviderCredentialPool {
  const providers: Partial<Record<AgentProvider, ProviderCredentialRecord>> = {}
  for (const [provider, record] of Object.entries(pool.providers) as Array<[AgentProvider, ProviderCredentialRecord]>) {
    const redactedCredentials: Record<string, string> = {}
    for (const key of Object.keys(record.credentials)) {
      redactedCredentials[key] = "[redacted]"
    }
    providers[provider] = {
      ...record,
      credentials: redactedCredentials,
      config: { ...record.config },
      provenance: { ...record.provenance },
    }
  }
  return {
    ...pool,
    providers,
  }
}

export function summarizeProviderCredentialPool(pool: ProviderCredentialPool): ProviderCredentialPoolSummary {
  return {
    providers: (Object.entries(pool.providers) as Array<[AgentProvider, ProviderCredentialRecord]>).map(([, record]) => ({
      provider: record.provider,
      revision: record.revision,
      source: record.provenance.source,
      updatedAt: record.updatedAt,
      credentialFields: Object.keys(record.credentials).sort(),
      configFields: Object.keys(record.config).sort(),
    })),
  }
}

export function resetProviderCredentialCache(): void {
  cachedPools = new Map()
}
