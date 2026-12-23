import { spawnSync as defaultSpawnSync } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { githubDeviceLogin } from "./github-device-login"
import { emitNervesEvent } from "../../nerves/runtime"
import { getAgentBundlesRoot, normalizeSenses, PROVIDER_CREDENTIALS, type AgentConfig, type AgentProvider, type AgentSensesConfig } from "../identity"
import { migrateAgentConfigV1ToV2 } from "../migrate-config"
import { isV2Bundle } from "../daemon/v2-daemon"
import { hasV2LaneKeys, withV1LaneKeys, writeAgentConfigFile } from "../lane-keys"
import { resolveModelForProviderSelection } from "../provider-models"
import { validateAgentDisplayName } from "../../senses/shepherd/agent-presentation"
import type { Facing } from "@ouro.bot/friends"
import type { HatchCredentialsInput } from "../hatch/hatch-flow"
import { accountKey, discoverAccountPool, serializeAccountPool, type AccountPoolSettings } from "../providers/account-pool"
import {
  providerCredentialItemName,
  refreshProviderCredentialPool,
  splitProviderCredentialFields,
  upsertProviderCredential,
} from "../provider-credentials"
import { isCredentialVaultNotConfiguredError, vaultCreateRecoverFix, vaultUnlockReplaceRecoverFix } from "../../repertoire/vault-unlock"

const ANTHROPIC_SETUP_TOKEN_PREFIX = "sk-ant-oat01-"
const ANTHROPIC_SETUP_TOKEN_MIN_LENGTH = 80
const CODEX_LOCAL_TOKEN_REFRESH_MARGIN_MS = 5 * 60 * 1000

export interface RuntimeAuthInput {
  agentName: string
  provider: AgentProvider
  promptInput?: (question: string) => Promise<string>
  promptSecret?: (question: string) => Promise<string>
  onProgress?: (message: string) => void
  /** Anthropic only: store this API key (API-key mode) instead of running the setup-token flow. */
  apiKey?: string
  /** Anthropic API-key mode only: the API base URL to store with the key, such as a credit gateway. */
  baseUrl?: string
}

export interface RuntimeAuthDeps {
  bundlesRoot?: string
  homeDir?: string
  spawnSync?: typeof defaultSpawnSync
  now?: () => Date
  /** GitHub device login for hosts without `gh`; shows the code and returns the token. */
  githubDeviceLogin?: (showCode: (message: string) => void) => Promise<string>
}

export interface RuntimeAuthResult {
  agentName: string
  provider: AgentProvider
  message: string
  credentialPath: string
  credentials: HatchCredentialsInput
}

export interface HatchCredentialResolutionInput {
  agentName: string
  provider: AgentProvider
  credentials?: HatchCredentialsInput
  promptInput?: (question: string) => Promise<string>
  runAuthFlow?: (input: RuntimeAuthInput) => Promise<RuntimeAuthResult>
  onProgress?: (message: string) => void
}

function assertPersistentProviderCredentialsAllowed(agentName: string): void {
  if (agentName === "SerpentGuide") {
    throw new Error("SerpentGuide uses provider credentials in memory during hatch bootstrap; persistent SerpentGuide auth is not supported.")
  }
}

function readJsonRecord(filePath: string, label: string): Record<string, unknown> {
  try {
    const raw = fs.readFileSync(filePath, "utf8")
    const parsed = JSON.parse(raw) as unknown
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      throw new Error("expected object")
    }
    return parsed as Record<string, unknown>
  } catch (error) {
    throw new Error(`Failed to read ${label} at ${filePath}: ${String(error)}`)
  }
}

export function readAgentConfigForAgent(
  agentName: string,
  bundlesRoot = getAgentBundlesRoot(),
  /** Whether a lane that is missing or names a provider this CLI doesn't know is an error. Pass "checked" to use a
   * lane's provider or model, "unchecked" to replace a lane. By default only a v1 agent's lanes are checked: ouro-v2
   * reads its own, and has providers this CLI lacks. */
  lanes?: "checked" | "unchecked",
): { configPath: string; config: AgentConfig & { senses: AgentSensesConfig } } {
  const agentRoot = path.join(bundlesRoot, `${agentName}.ouro`)
  const configPath = path.join(agentRoot, "agent.json")
  let parsed = readJsonRecord(configPath, "agent config")

  // Inline migration: v1 -> v2
  const version = typeof parsed.version === "number" ? parsed.version : 1
  if (version < 2) {
    migrateAgentConfigV1ToV2(agentRoot)
    parsed = readJsonRecord(configPath, "agent config")
  }

  const runsOnV2 = isV2Bundle(agentRoot) || hasV2LaneKeys(parsed)
  const checkLanes = (lanes ?? (runsOnV2 ? "unchecked" : "checked")) === "checked"
  parsed = withV1LaneKeys(parsed, runsOnV2)

  // Validate v2 required facing fields
  const humanFacing = parsed.humanFacing as Record<string, unknown> | undefined
  const agentFacing = parsed.agentFacing as Record<string, unknown> | undefined
  if (checkLanes && (!humanFacing || typeof humanFacing !== "object")) {
    throw new Error(`agent.json at ${configPath} has unsupported provider '${String(parsed.provider)}'`)
  }
  const provider = humanFacing?.provider
  if (
    checkLanes &&
    provider !== "azure" &&
    provider !== "anthropic" &&
    provider !== "minimax" &&
    provider !== "openai-codex" &&
    provider !== "github-copilot" &&
    provider !== "openai-compatible" &&
    provider !== "openai-compatible-gemini"
  ) {
    throw new Error(`agent.json at ${configPath} has unsupported provider '${String(provider)}'`)
  }
  if (checkLanes && (!agentFacing || typeof agentFacing !== "object")) {
    throw new Error(`agent.json at ${configPath} has unsupported provider '${String(parsed.provider)}'`)
  }

  // Spread-with-validation: same pattern as loadAgentConfig to eliminate
  // the unvalidated-pass-through bug class. The spread carries through
  // every field present in parsed; senses goes through the same
  // normalization as loadAgentConfig so the two entry points return
  // equivalent configs for the same file.
  const config: AgentConfig & { senses: AgentSensesConfig } = {
    ...(parsed as unknown as AgentConfig),
    displayName: validateAgentDisplayName(parsed.displayName),
    senses: normalizeSenses(parsed.senses, configPath),
  }

  return {
    configPath,
    config,
  }
}

export function writeAgentProviderSelection(
  agentName: string,
  facing: Facing,
  provider: AgentProvider,
  bundlesRoot = getAgentBundlesRoot(),
): string {
  const { configPath, config } = readAgentConfigForAgent(agentName, bundlesRoot, "checked")
  const facingKey = facing === "human" ? "humanFacing" : "agentFacing"
  const previousFacing = config[facingKey]
  const resolved = resolveModelForProviderSelection(provider, previousFacing.model)
  const nextConfig = {
    ...config,
    [facingKey]: { ...previousFacing, provider, model: resolved.model },
  }
  writeAgentConfigFile(configPath, nextConfig)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.auth_provider_selected",
    message: "updated agent provider selection after auth flow",
    meta: {
      agentName,
      facing,
      provider,
      previousProvider: previousFacing.provider,
      previousModel: previousFacing.model,
      model: resolved.model,
      preservedModel: resolved.preserved,
      configPath,
    },
  })
  return configPath
}

export async function storeProviderCredentials(
  agentName: string,
  provider: AgentProvider,
  credentials: HatchCredentialsInput,
  deps: { now?: Date; onProgress?: (message: string) => void } = {},
): Promise<{ credentialPath: string }> {
  assertPersistentProviderCredentialsAllowed(agentName)
  const split = splitProviderCredentialFields(provider, credentials as Record<string, unknown>)
  await upsertProviderCredential({
    agentName,
    provider,
    credentials: split.credentials,
    config: split.config,
    provenance: { source: "auth-flow" },
    now: deps.now,
    onProgress: deps.onProgress,
  })
  return { credentialPath: providerCredentialItemName(provider) }
}

export function writeAgentModel(
  agentName: string,
  facing: Facing,
  modelName: string,
  deps: { bundlesRoot?: string } = {},
): { configPath: string; provider: AgentProvider; previousModel: string } {
  const { configPath, config } = readAgentConfigForAgent(agentName, deps.bundlesRoot, "checked")
  const facingKey = facing === "human" ? "humanFacing" : "agentFacing"
  const facingBlock = config[facingKey]
  const previousModel = facingBlock.model
  const provider = facingBlock.provider
  const nextConfig = {
    ...config,
    [facingKey]: { ...facingBlock, model: modelName },
  }
  writeAgentConfigFile(configPath, nextConfig)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.config_model_updated",
    message: "updated agent model in agent.json",
    meta: { agentName, facing, provider, modelName, previousModel, configPath },
  })
  return { configPath, provider, previousModel }
}

function decodeJwtPayload(token: string): Record<string, unknown> | null {
  const parts = token.split(".")
  if (parts.length < 2 || !parts[1]) return null
  try {
    const base64 = parts[1]
      .replace(/-/g, "+")
      .replace(/_/g, "/")
      .padEnd(Math.ceil(parts[1].length / 4) * 4, "=")
    const parsed = JSON.parse(Buffer.from(base64, "base64").toString("utf8")) as unknown
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null
    return parsed as Record<string, unknown>
  } catch {
    return null
  }
}

function readJwtExpiresAt(token: string): number | undefined {
  const payload = decodeJwtPayload(token)
  const exp = payload?.exp
  if (typeof exp !== "number" || !Number.isFinite(exp) || exp <= 0) return undefined
  return Math.floor(exp * 1000)
}

function isFreshCodexToken(credentials: HatchCredentialsInput, now: Date): boolean {
  if (!credentials.oauthAccessToken) return false
  if (typeof credentials.expiresAt !== "number") return false
  return credentials.expiresAt > now.getTime() + CODEX_LOCAL_TOKEN_REFRESH_MARGIN_MS
}

function readCodexLocalAuthCredentials(homeDir: string): HatchCredentialsInput {
  const authPath = path.join(homeDir, ".codex", "auth.json")
  try {
    const raw = fs.readFileSync(authPath, "utf8")
    const parsed = JSON.parse(raw) as { tokens?: { access_token?: unknown; refresh_token?: unknown } }
    const accessToken = typeof parsed.tokens?.access_token === "string" ? parsed.tokens.access_token.trim() : ""
    if (!accessToken) return {}
    const refreshToken = typeof parsed.tokens?.refresh_token === "string" ? parsed.tokens.refresh_token.trim() : ""
    const expiresAt = readJwtExpiresAt(accessToken)
    return {
      oauthAccessToken: accessToken,
      ...(refreshToken ? { refreshToken } : {}),
      ...(expiresAt ? { expiresAt } : {}),
    }
  } catch {
    return {}
  }
}

function isCodexLoginStatusReady(result: ReturnType<typeof defaultSpawnSync>): boolean {
  if (result.error || result.status !== 0) return false
  const output = `${typeof result.stdout === "string" ? result.stdout : ""}\n${typeof result.stderr === "string" ? result.stderr : ""}`
  return output.toLowerCase().includes("logged in")
}

function ensurePromptInput(promptInput: RuntimeAuthInput["promptInput"], provider: AgentProvider): (question: string) => Promise<string> {
  if (promptInput) return promptInput
  throw new Error(`No prompt input is available for ${provider} authentication.`)
}

function writeAuthProgress(input: { onProgress?: (message: string) => void }, message: string): void {
  input.onProgress?.(message)
}

function isVaultStoreUnlockError(message: string): boolean {
  return (
    message.includes("bw CLI could not use the local Bitwarden session because it is locked, missing, or expired") ||
    message.includes("bw CLI rejected the saved vault unlock secret for this machine")
  )
}

function formatVaultStoreError(agentName: string, provider: AgentProvider, error: unknown): Error {
  const message = error instanceof Error ? error.message : String(error)
  if (message.startsWith("credential stored in vault, but the in-memory provider credential pool could not be refreshed:")) {
    return new Error(
      `provider authentication succeeded and ${provider} credentials were stored in ${agentName}'s vault, ` +
      `but the in-memory provider credential pool refresh failed: ${message.replace("credential stored in vault, but the in-memory provider credential pool could not be refreshed: ", "")}`,
    )
  }
  const retry = `Then retry 'ouro auth --agent ${agentName} --provider ${provider}'.`
  if (isVaultStoreUnlockError(message)) {
    return new Error(
      `provider authentication succeeded, but storing ${provider} credentials in ${agentName}'s vault failed: ${message}\n` +
      vaultUnlockReplaceRecoverFix(agentName, retry),
    )
  }
  return new Error(
    `provider authentication succeeded, but storing ${provider} credentials in ${agentName}'s vault failed: ${message}\n${retry}`,
  )
}

function validateAnthropicToken(token: string): string {
  const trimmed = token.trim()
  if (!trimmed) {
    throw new Error("No Anthropic setup token was provided.")
  }
  if (!trimmed.startsWith(ANTHROPIC_SETUP_TOKEN_PREFIX)) {
    throw new Error(`Invalid Anthropic setup token format. Expected prefix ${ANTHROPIC_SETUP_TOKEN_PREFIX}.`)
  }
  if (trimmed.length < ANTHROPIC_SETUP_TOKEN_MIN_LENGTH) {
    throw new Error("Anthropic setup token looks too short.")
  }
  return trimmed
}

/** The agent's `accountPool` settings, or null when it has none (or its bundle can't be read here). */
export function readAccountPoolSettings(agentName: string, bundlesRoot?: string): AccountPoolSettings | null {
  try {
    const settings = readAgentConfigForAgent(agentName, bundlesRoot).config.accountPool
    return settings && typeof settings === "object" ? settings : null
  } catch {
    return null
  }
}

/**
 * Discover the agent's Copilot account pool: every eligible account signed in to the Copilot app, each
 * checked on its own host. The first account is also the single-account credential, so older runtimes
 * keep working.
 */
export async function collectGithubCopilotPoolCredentials(
  input: RuntimeAuthInput,
  settings: AccountPoolSettings,
  deps: RuntimeAuthDeps,
): Promise<HatchCredentialsInput> {
  /* v8 ignore next -- tests always inject spawnSync; the default is for production @preserve */
  const spawnSync = deps.spawnSync ?? defaultSpawnSync
  writeAuthProgress(input, "discovering the Copilot accounts signed in on this machine...")
  const discovery = await discoverAccountPool(settings, { spawnSync, homeDir: deps.homeDir })
  for (const skipped of discovery.skipped) writeAuthProgress(input, `skipped ${skipped.key}: ${skipped.reason}`)
  const [first] = discovery.accounts
  if (!first) {
    throw new Error(`No eligible Copilot account is signed in on this machine for ${input.agentName}. Sign one in to the Copilot app and the GitHub CLI (\`gh auth login --hostname <host>\`), then retry.`)
  }
  const credentials: HatchCredentialsInput = {
    githubToken: first.githubToken,
    baseUrl: first.baseUrl,
    accountPool: serializeAccountPool(discovery.accounts),
  }
  const fleet = settings.fleet
  if (fleet?.gistId) {
    const result = spawnSync("gh", ["auth", "token", "--hostname", "github.com", ...(fleet.user ? ["--user", fleet.user] : [])], { encoding: "utf8" })
    const token = result.status === 0 && result.stdout ? String(result.stdout).trim() : ""
    if (token) {
      credentials.fleetGistToken = token
      credentials.fleetGistId = fleet.gistId
      if (fleet.machine) credentials.fleetMachine = fleet.machine
    } else {
      writeAuthProgress(input, "no github.com token for the fleet gist; burn publishing stays off")
    }
  }
  writeAuthProgress(input, `account pool: ${discovery.accounts.map(accountKey).join(", ")}`)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.auth_account_pool",
    message: "discovered the github-copilot account pool for runtime auth",
    meta: { agentName: input.agentName, accounts: discovery.accounts.map(accountKey), fleet: Boolean(credentials.fleetGistToken) },
  })
  return credentials
}

/** Ask GitHub which Copilot API endpoint serves this token's account (`endpoints.api`). */
export async function discoverGithubCopilotBaseUrl(token: string, fetchImpl: typeof fetch = fetch): Promise<string> {
  const response = await fetchImpl("https://api.github.com/copilot_internal/user", {
    headers: { Authorization: `Bearer ${token}` },
  })
  if (!response.ok) {
    throw new Error(`GitHub Copilot endpoint discovery failed (HTTP ${response.status}). Ensure your GitHub account has Copilot access.`)
  }
  const body = await response.json() as { endpoints?: { api?: string } }
  const baseUrl = body?.endpoints?.api
  if (!baseUrl) {
    throw new Error("GitHub Copilot endpoint discovery returned no endpoints.api. Ensure your GitHub account has Copilot access.")
  }
  return baseUrl
}

export async function collectRuntimeAuthCredentials(
  input: RuntimeAuthInput,
  deps: RuntimeAuthDeps,
): Promise<HatchCredentialsInput> {
  const spawnSync = deps.spawnSync ?? defaultSpawnSync
  const homeDir = deps.homeDir ?? os.homedir()
  const now = deps.now ?? (() => new Date())

  if (input.provider === "openai-compatible" || input.provider === "openai-compatible-gemini") {
    // needs-terminal is the code the ouro auth card names for this refusal.
    if (!input.promptSecret) throw Object.assign(new Error(`${input.provider} API key entry requires an interactive terminal so the secret can be hidden.`), { code: "needs-terminal" })
    const apiKey = (await input.promptSecret(`${input.provider === "openai-compatible" ? "Z.ai" : "Gemini"} API key: `)).trim()
    if (!apiKey) throw new Error(`${input.provider} API key is required.`)
    return {
      apiKey,
      baseUrl: input.provider === "openai-compatible"
        ? "https://api.z.ai/api/paas/v4/"
        : "https://generativelanguage.googleapis.com/v1beta/openai/",
    }
  }

  if (input.provider === "github-copilot") {
    const poolSettings = readAccountPoolSettings(input.agentName, deps.bundlesRoot)
    if (poolSettings) return collectGithubCopilotPoolCredentials(input, poolSettings, deps)
    let token = process.env.GH_TOKEN?.trim() || process.env.GITHUB_TOKEN?.trim() || ""
    let ghInstalled = true
    if (!token) {
      writeAuthProgress(input, "checking GitHub CLI credentials...")
      const result = spawnSync("gh", ["auth", "token"], { encoding: "utf8" })
      ghInstalled = (result.error as NodeJS.ErrnoException | undefined)?.code !== "ENOENT"
      token = (result.status === 0 && result.stdout ? result.stdout.trim() : "")
    }
    if (!token && !ghInstalled) {
      // No gh on this host (an appliance, a container): GitHub's device flow needs only a code entered elsewhere.
      writeAuthProgress(input, "starting GitHub device login...")
      const deviceLogin = deps.githubDeviceLogin ?? githubDeviceLogin
      // Callers without a progress view (the cold hatch prompt) still need to see the code.
      const showCode = input.onProgress ?? ((message: string) => { process.stderr.write(`${message}\n`) })
      token = await deviceLogin(showCode)
    }
    if (!token) {
      writeAuthProgress(input, "starting GitHub login...")
      emitNervesEvent({
        component: "daemon",
        event: "daemon.auth_gh_login_start",
        message: "starting gh auth login for runtime auth",
        meta: { agentName: input.agentName },
      })
      const loginResult = spawnSync("gh", ["auth", "login"], { stdio: "inherit" })
      if (loginResult.status !== 0) {
        throw new Error("'gh auth login' failed. Install the GitHub CLI (gh) and try again.")
      }
      const retryResult = spawnSync("gh", ["auth", "token"], { encoding: "utf8" })
      /* v8 ignore next -- branch: retry after login always succeeds in tests @preserve */
      token = (retryResult.status === 0 && retryResult.stdout ? retryResult.stdout.trim() : "")
      /* v8 ignore next -- defensive: gh auth login succeeded but token still missing @preserve */
      if (!token) {
        throw new Error("gh auth login completed but no token was found. Run `gh auth login` and try again.")
      }
    }
    writeAuthProgress(input, "checking GitHub Copilot access...")
    const baseUrl = await discoverGithubCopilotBaseUrl(token)
    return { githubToken: token, baseUrl }
  }

  if (input.provider === "openai-codex") {
    writeAuthProgress(input, "checking local Codex login...")
    const localStatus = spawnSync("codex", ["login", "status"], { encoding: "utf8" })
    const localCredentials = readCodexLocalAuthCredentials(homeDir)
    if (isCodexLoginStatusReady(localStatus) && isFreshCodexToken(localCredentials, now())) {
      writeAuthProgress(input, "using existing openai-codex local login...")
      return localCredentials
    }

    emitNervesEvent({
      component: "daemon",
      event: "daemon.auth_codex_login_start",
      message: "starting codex login for runtime auth",
      meta: { agentName: input.agentName },
    })
    writeAuthProgress(input, "starting openai-codex browser login...")
    const result = spawnSync("codex", ["login"], { stdio: "inherit" })
    if (result.error) {
      throw new Error(`Failed to run 'codex login': ${result.error.message}`)
    }
    if (result.status !== 0) {
      throw new Error(`'codex login' exited with status ${result.status}.`)
    }
    writeAuthProgress(input, "openai-codex login complete; reading local Codex token...")
    const credentials = readCodexLocalAuthCredentials(homeDir)
    if (!credentials.oauthAccessToken) {
      throw new Error("Codex login completed but no token was found in ~/.codex/auth.json. Re-run `codex login` and try again.")
    }
    return credentials
  }

  if (input.provider === "anthropic" && input.apiKey) {
    emitNervesEvent({
      component: "daemon",
      event: "daemon.auth_anthropic_api_key",
      message: "storing anthropic API key for runtime auth",
      meta: { agentName: input.agentName, hasBaseUrl: !!input.baseUrl },
    })
    writeAuthProgress(input, "using the supplied anthropic API key...")
    return { apiKey: input.apiKey.trim(), ...(input.baseUrl ? { baseUrl: input.baseUrl } : {}) }
  }

  if (input.provider === "anthropic") {
    emitNervesEvent({
      component: "daemon",
      event: "daemon.auth_claude_setup_start",
      message: "starting claude setup-token for runtime auth",
      meta: { agentName: input.agentName },
    })
    writeAuthProgress(input, "starting anthropic setup-token flow...")
    const result = spawnSync("claude", ["setup-token"], { stdio: "inherit" })
    if (result.error) {
      throw new Error(`Failed to run 'claude setup-token': ${result.error.message}`)
    }
    if (result.status !== 0) {
      throw new Error(`'claude setup-token' exited with status ${result.status}.`)
    }
    const prompt = ensurePromptInput(input.promptInput, input.provider)
    const setupToken = validateAnthropicToken(await prompt("Paste the setup token from `claude setup-token`: "))

    // Exchange the setup token for an access+refresh token pair so auto-refresh works.
    // The setup token IS the initial access token — we use it as a refresh token to
    // get back a proper token pair from the OAuth endpoint.
    /* v8 ignore start -- token exchange: requires live Anthropic OAuth endpoint @preserve */
    try {
      const { refreshAnthropicToken } = await import("../providers/anthropic-token")
      writeAuthProgress(input, "exchanging anthropic setup token...")
      const tokenState = await refreshAnthropicToken(setupToken)
      if (tokenState) {
        return {
          setupToken: tokenState.accessToken,
          refreshToken: tokenState.refreshToken,
          expiresAt: tokenState.expiresAt,
        } as HatchCredentialsInput
      }
    } catch {
      // Exchange failed — use the raw setup token as-is (it'll work until expiry)
    }
    /* v8 ignore stop */
    return { setupToken }
  }

  // Generic prompt-for-fields fallback (minimax, azure, any future simple providers)
  const prompt = ensurePromptInput(input.promptInput, input.provider)
  const desc = PROVIDER_CREDENTIALS[input.provider]
  const creds: HatchCredentialsInput = {}
  for (const field of desc.required) {
    /* v8 ignore next -- fallback: all current providers define promptLabels for required fields @preserve */
    const label = desc.promptLabels[field] ?? field
    const value = (await prompt(`${label}: `)).trim()
    if (!value) throw new Error(`${label} is required.`)
    ;(creds as Record<string, string>)[field] = value
  }
  return creds
}

/** True when the record holds `required` or one of the provider's alternative field sets in full. */
function hasRequiredProviderCredentials(provider: AgentProvider, record: Record<string, unknown>): boolean {
  const requirements = PROVIDER_CREDENTIALS[provider]
  return [requirements.required, ...(requirements.alternativeRequired ?? [])].some((fields) => fields.every((key) => !!record[key]))
}

export async function resolveHatchCredentials(
  input: HatchCredentialResolutionInput,
): Promise<HatchCredentialsInput> {
  const credentials: HatchCredentialsInput = { ...(input.credentials ?? {}) }

  // If all required fields are already provided, return as-is
  const cred = credentials as Record<string, unknown>
  if (hasRequiredProviderCredentials(input.provider, cred)) return credentials

  // Try the full auth flow (wraps collectRuntimeAuthCredentials + writes secrets)
  if (input.runAuthFlow) {
    const result = await input.runAuthFlow({
      agentName: input.agentName,
      provider: input.provider,
      promptInput: input.promptInput,
      onProgress: input.onProgress,
    })
    Object.assign(credentials, result.credentials)
    /* v8 ignore next 3 -- branch: auth flow always fills all required fields in production @preserve */
    if (hasRequiredProviderCredentials(input.provider, credentials as Record<string, unknown>)) {
      return credentials
    }
  }

  // Prompt for any still-missing required fields
  /* v8 ignore next -- guard: no promptInput means we can't collect remaining fields @preserve */
  if (input.promptInput) {
    const desc = PROVIDER_CREDENTIALS[input.provider]
    for (const field of desc.required) {
      if (!(cred as Record<string, string>)[field]) {
        const label = desc.promptLabels[field] ?? field
        ;(cred as Record<string, string>)[field] = await input.promptInput(`${label}: `)
      }
    }
  }

  return credentials
}

export async function runRuntimeAuthFlow(
  input: RuntimeAuthInput,
  deps: RuntimeAuthDeps = {},
): Promise<RuntimeAuthResult> {
  assertPersistentProviderCredentialsAllowed(input.agentName)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.auth_flow_start",
    message: "starting runtime auth flow",
    meta: { agentName: input.agentName, provider: input.provider },
  })

  writeAuthProgress(input, `checking ${input.agentName}'s vault access...`)
  const vault = await refreshProviderCredentialPool(input.agentName, {
    providers: [input.provider],
    onProgress: (message) => writeAuthProgress(input, message),
  })
  if (!vault.ok && vault.reason === "unavailable") {
    const fix = isCredentialVaultNotConfiguredError(vault.error)
      ? vaultCreateRecoverFix(
        input.agentName,
        `Then retry 'ouro auth --agent ${input.agentName} --provider ${input.provider}'.`,
      )
      : vaultUnlockReplaceRecoverFix(
        input.agentName,
        `Then retry 'ouro auth --agent ${input.agentName} --provider ${input.provider}'.`,
      )
    throw new Error(`${vault.error}\n${fix}`)
  }

  const credentials = await collectRuntimeAuthCredentials(input, deps)
  let credentialPath: string
  try {
    ;({
      credentialPath,
    } = await storeProviderCredentials(input.agentName, input.provider, credentials, {
      onProgress: (message) => writeAuthProgress(input, message),
    }))
  } catch (error) {
    throw formatVaultStoreError(input.agentName, input.provider, error)
  }
  writeAuthProgress(input, `credentials stored at ${credentialPath}; in-memory provider credential pool refreshed.`)

  emitNervesEvent({
    component: "daemon",
    event: "daemon.auth_flow_end",
    message: "completed runtime auth flow",
    meta: { agentName: input.agentName, provider: input.provider, credentialPath },
  })

  return {
    agentName: input.agentName,
    provider: input.provider,
    credentialPath,
    message: `authenticated ${input.agentName} with ${input.provider}`,
    credentials,
  }
}
