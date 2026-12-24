import type { ProviderErrorClassification, ProviderRuntime } from "./core"
import { PROVIDER_CREDENTIALS, type AgentProvider } from "./identity"
import type {
  AnthropicProviderConfig,
  AzureProviderConfig,
  GithubCopilotProviderConfig,
  MinimaxProviderConfig,
  OpenAICodexProviderConfig,
  OpenAICompatibleProviderConfig,
} from "./config"
import { getDefaultModelForProvider } from "./provider-models"
import { emitNervesEvent } from "../nerves/runtime"
import {
  runProviderAttempt,
  type ProviderAttemptPolicy,
  type ProviderAttemptRecord,
} from "./provider-attempt"
import { refreshProviderCredentialPool } from "./provider-credentials"

export type PingResult =
  | { ok: true; attempts?: ProviderAttemptRecord[] }
  | { ok: false; classification: ProviderErrorClassification; message: string; attempts?: ProviderAttemptRecord[] }

export type ProviderRuntimeConfig =
  | AnthropicProviderConfig
  | AzureProviderConfig
  | GithubCopilotProviderConfig
  | MinimaxProviderConfig
  | OpenAICodexProviderConfig
  | OpenAICompatibleProviderConfig

export interface ProviderPingOptions {
  model?: string
  attemptPolicy?: Partial<ProviderAttemptPolicy>
  timeoutMs?: number
  sleep?: (delayMs: number) => Promise<void>
  onAttemptStart?: (attempt: number, maxAttempts: number) => void | Promise<void>
  onRetry?: (record: ProviderAttemptRecord, maxAttempts: number) => void | Promise<void>
}

const PING_TIMEOUT_MS = 10_000
const DEFAULT_AZURE_API_VERSION = "2025-04-01-preview"

/**
 * Strip raw JSON/HTML API response bodies from error messages.
 * SDK errors often include the full response: "400 {"type":"error",...}" or "403 <html>...".
 * Extract just the HTTP status and a short human-readable summary.
 */
export function sanitizeErrorMessage(message: string): string {
  const statusMatch = message.match(/^(\d{3})\s/)
  if (!statusMatch) return message

  const status = statusMatch[1]
  const body = message.slice(status.length).trim()

  // HTML response (Cloudflare challenge, error pages, etc.)
  if (body.startsWith("<") || body.includes("<!DOCTYPE") || body.includes("<html")) {
    return `HTTP ${status}`
  }

  // JSON response
  if (body.startsWith("{")) {
    try {
      const json = JSON.parse(body)
      const inner = json?.error?.message
      if (typeof inner === "string" && inner && inner !== "Error") {
        return `${status} ${inner}`
      }
    } catch { /* not valid JSON */ }
    return `HTTP ${status}`
  }

  // Already clean (e.g., "401 Provided authentication token is expired.")
  return message
}

function normalizePingTimeoutMs(timeoutMs: number | undefined): number {
  if (timeoutMs === undefined) return PING_TIMEOUT_MS
  if (!Number.isFinite(timeoutMs)) return PING_TIMEOUT_MS
  return Math.max(1, Math.floor(timeoutMs))
}

function createPingTimeoutError(timeoutMs: number): Error {
  return Object.assign(new Error(`provider ping timed out after ${timeoutMs}ms`), {
    code: "ETIMEDOUT",
  })
}

async function runPingWithHardTimeout(runtime: ProviderRuntime, timeoutMs: number): Promise<void> {
  const controller = new AbortController()
  let timeout!: ReturnType<typeof setTimeout>
  const timeoutPromise = new Promise<never>((_, reject) => {
    timeout = setTimeout(() => {
      controller.abort()
      reject(createPingTimeoutError(timeoutMs))
    }, timeoutMs)
  })
  try {
    await Promise.race([
      Promise.resolve().then(() => runtime.ping(controller.signal)),
      timeoutPromise,
    ])
  } finally {
    clearTimeout(timeout)
  }
}

function hasEmptyCredentials(provider: AgentProvider, config: ProviderRuntimeConfig): boolean {
  const record = config as unknown as Record<string, unknown>
  if (provider === "azure") {
    const hasManagedIdentity =
      typeof record.endpoint === "string" && record.endpoint.length > 0 &&
      typeof record.deployment === "string" && record.deployment.length > 0 &&
      typeof record.managedIdentityClientId === "string" && record.managedIdentityClientId.length > 0
    if (hasManagedIdentity) return false
  }
  const requirements = PROVIDER_CREDENTIALS[provider]
  return ![requirements.required, ...(requirements.alternativeRequired ?? [])].some((fields) => fields.every((key) => !!record[key]))
}

/**
 * Each provider's module (and the SDK it wraps) loads only when that provider
 * is pinged, so a daemon checking one agent's provider loads one SDK, not all.
 */
export async function createProviderRuntimeForConfig(
  provider: AgentProvider,
  config: ProviderRuntimeConfig,
  options: { model?: string } = {},
): Promise<ProviderRuntime> {
  // Use the same provider defaults as auth switch and hatch so verification
  // cannot drift to stale provider/model pairings, and pass the checked
  // credentials directly so daemon-side pings do not depend on --agent globals.
  const resolvedModel = options.model ?? getDefaultModelForProvider(provider)
  switch (provider) {
    case "anthropic":
      return (await import("./providers/anthropic")).createAnthropicProviderRuntime(resolvedModel, config as AnthropicProviderConfig)
    case "azure":
      return (await import("./providers/azure")).createAzureProviderRuntime(resolvedModel, {
        ...(config as AzureProviderConfig),
        apiVersion: (config as AzureProviderConfig).apiVersion ?? DEFAULT_AZURE_API_VERSION,
      })
    case "minimax":
      return (await import("./providers/minimax")).createMinimaxProviderRuntime(resolvedModel, config as MinimaxProviderConfig)
    case "openai-codex":
      return (await import("./providers/openai-codex")).createOpenAICodexProviderRuntime(resolvedModel, config as OpenAICodexProviderConfig)
    case "github-copilot":
      return (await import("./providers/github-copilot")).createGithubCopilotProviderRuntime(resolvedModel, config as GithubCopilotProviderConfig)
    case "openai-compatible":
    case "openai-compatible-gemini":
      return (await import("./providers/openai-compatible")).createOpenAICompatibleProviderRuntime(provider, resolvedModel, config as OpenAICompatibleProviderConfig)
    default:
      throw new Error(`unsupported provider for ping: ${provider}`)
  }
}


export async function pingProvider(
  provider: AgentProvider,
  config: ProviderRuntimeConfig,
  options: ProviderPingOptions = {},
): Promise<PingResult> {
  if (hasEmptyCredentials(provider, config)) {
    return { ok: false, classification: "auth-failure", message: "no credentials configured" }
  }

  let runtime: ProviderRuntime
  try {
    runtime = await createProviderRuntimeForConfig(provider, config, { model: options.model })
  /* v8 ignore start -- factory creation failure: tested via individual provider init tests @preserve */
  } catch (error) {
    return {
      ok: false,
      classification: "auth-failure",
      message: error instanceof Error ? error.message : String(error),
    }
  }
  /* v8 ignore stop */

  const attempt = await runProviderAttempt({
    operation: "ping",
    provider,
    model: runtime.model,
    classifyError: (error) => runtime.classifyError(error),
    policy: {
      maxAttempts: 3,
      baseDelayMs: 0,
      backoffMultiplier: 2,
      ...options.attemptPolicy,
    },
    sleep: options.sleep,
    onAttemptStart: options.onAttemptStart,
    onRetry: options.onRetry,
    run: async () => {
      await runPingWithHardTimeout(runtime, normalizePingTimeoutMs(options.timeoutMs))
    },
  })

  if (attempt.ok) {
    return { ok: true, attempts: attempt.attempts }
  }

  emitNervesEvent({
    component: "engine",
    event: "engine.provider_ping_fail",
    message: `provider ping failed: ${provider}`,
    meta: { provider, classification: attempt.classification, error: attempt.error.message },
  })
  return {
    ok: false,
    classification: attempt.classification,
    message: sanitizeErrorMessage(attempt.error.message),
    attempts: attempt.attempts,
  }
}

export type HealthInventoryResult = Partial<Record<AgentProvider, PingResult>>

export interface HealthInventoryDeps {
  ping?: typeof pingProvider
}

const PINGABLE_PROVIDERS: AgentProvider[] = ["anthropic", "openai-codex", "azure", "minimax", "github-copilot", "openai-compatible", "openai-compatible-gemini"]

export async function runHealthInventory(
  agentName: string,
  currentProvider: AgentProvider,
  deps: HealthInventoryDeps = {},
): Promise<HealthInventoryResult> {
  /* v8 ignore next -- default: tests inject ping dep @preserve */
  const ping = deps.ping ?? pingProvider
  const poolResult = await refreshProviderCredentialPool(agentName)
  const providers = PINGABLE_PROVIDERS.filter((p) => p !== currentProvider)
  if (!poolResult.ok) {
    return Object.fromEntries(providers.map((provider) => [
      provider,
      { ok: false, classification: "auth-failure", message: poolResult.error },
    ])) as HealthInventoryResult
  }

  const results = await Promise.all(
    providers.map(async (provider) => {
      const record = poolResult.pool.providers[provider]
      if (!record) {
        return [provider, { ok: false, classification: "auth-failure", message: "no credentials configured" } as PingResult] as const
      }
      const config = { ...record.config, ...record.credentials }
      const result = await ping(provider, config as unknown as ProviderRuntimeConfig)
      return [provider, result] as const
    }),
  )

  const inventory: HealthInventoryResult = {}
  for (const [provider, result] of results) {
    inventory[provider] = result
  }
  return inventory
}
