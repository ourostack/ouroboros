import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { loadProduct, PRODUCT_SEAM_VERSION } from "../../../heart/product/active"
import { execFileSync } from "child_process"
import { Readable } from "stream"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { registerGlobalLogSink } from "../../../nerves"
import { emitNervesEvent } from "../../../nerves/runtime"

vi.mock("os", async (importOriginal) => {
  const actual = await importOriginal<typeof import("os")>()
  return { ...actual, hostname: vi.fn(actual.hostname) }
})

vi.mock("../../../heart/provider-ping", () => ({
  pingProvider: vi.fn(),
}))

const mockProviderCredentials = vi.hoisted(() => ({
  pools: new Map<string, any>(),
  refreshProviderCredentialPool: vi.fn(async (agentName: string, options?: { onProgress?: (message: string) => void }) => {
    options?.onProgress?.(`reading vault items for ${agentName}...`)
    options?.onProgress?.("parsing provider credentials...")
    return mockProviderCredentials.pools.get(agentName) ?? {
      ok: true,
      poolPath: `vault:${agentName}:providers/*`,
      pool: {
        schemaVersion: 1,
        updatedAt: "2026-04-12T20:10:00.000Z",
        providers: {},
      },
    }
  }),
  readProviderCredentialPool: vi.fn((agentName: string) => {
    return mockProviderCredentials.pools.get(agentName) ?? {
      ok: false,
      reason: "missing",
      poolPath: `vault:${agentName}:providers/*`,
      error: "provider credentials have not been loaded from vault",
    }
  }),
}))

const mockVaultDeps = vi.hoisted(() => ({
  createVaultAccount: vi.fn(async () => ({ success: true })),
  resolveVaultUnlockStore: vi.fn(() => ({ kind: "plaintext-file", secure: false, location: "/tmp/ouro-unlock" })),
  storeVaultUnlockSecret: vi.fn(() => ({ kind: "plaintext-file", secure: false, location: "/tmp/ouro-unlock" })),
  getVaultUnlockStatus: vi.fn(() => ({
    configured: true,
    stored: false,
    store: { kind: "plaintext-file", secure: false, location: "/tmp/ouro-unlock" },
    fix: "run ouro vault unlock",
  })),
  resetCredentialStore: vi.fn(),
  probeCredentialVaultAccess: vi.fn(async () => undefined),
  credentialProbeGet: vi.fn(async () => null),
  credentialProbeList: vi.fn(async () => []),
  rawSecrets: new Map<string, string>(),
  storedItems: new Map<string, { username?: string; password: string; notes?: string }>(),
}))

const { fetchMock } = vi.hoisted(() => ({
  fetchMock: vi.fn(),
}))

vi.stubGlobal("fetch", fetchMock)

vi.mock("../../../heart/provider-credentials", async () => {
  const actual = await vi.importActual<typeof import("../../../heart/provider-credentials")>("../../../heart/provider-credentials")
  return {
    ...actual,
    refreshProviderCredentialPool: mockProviderCredentials.refreshProviderCredentialPool,
    readProviderCredentialPool: mockProviderCredentials.readProviderCredentialPool,
  }
})

vi.mock("../../../repertoire/vault-setup", () => ({
  createVaultAccount: (...args: unknown[]) => mockVaultDeps.createVaultAccount(...args),
}))

vi.mock("../../../repertoire/vault-unlock", async () => {
  const actual = await vi.importActual<typeof import("../../../repertoire/vault-unlock")>("../../../repertoire/vault-unlock")
  return {
    promptConfirmedVaultUnlockSecret: actual.promptConfirmedVaultUnlockSecret,
    vaultUnlockSecretName: actual.vaultUnlockSecretName,
    credentialVaultNotConfiguredError: (agentName: string, configPath: string) =>
      `credential vault is not configured in ${configPath}. Run 'ouro vault create --agent ${agentName}' to create this agent's vault before loading or storing credentials.`,
    storeVaultUnlockSecret: (...args: unknown[]) => mockVaultDeps.storeVaultUnlockSecret(...args),
    resolveVaultUnlockStore: (...args: unknown[]) => mockVaultDeps.resolveVaultUnlockStore(...args),
    getVaultUnlockStatus: (...args: unknown[]) => mockVaultDeps.getVaultUnlockStatus(...args),
    isCredentialVaultNotConfiguredError: (message: string) =>
      message.includes("credential vault is not configured in "),
    vaultCreateRecoverFix: (agentName: string) =>
      `Run 'ouro vault create --agent ${agentName}' to set up this agent's vault.`,
    vaultUnlockReplaceRecoverFix: (agentName: string) =>
      `Run 'ouro vault unlock --agent ${agentName}' or 'ouro vault replace --agent ${agentName}' if the secret is lost.`,
  }
})

const shareSecret = vi.hoisted(() => vi.fn())
const readSharedLogin = vi.hoisted(() => vi.fn())
vi.mock("../../../repertoire/tools-shared-logins", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../repertoire/tools-shared-logins")>()),
  readSharedLogin,
}))
vi.mock("../../../repertoire/shared-logins", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../repertoire/shared-logins")>()),
  shareSecret,
}))

vi.mock("../../../repertoire/credential-access", () => ({
  resetCredentialStore: () => mockVaultDeps.resetCredentialStore(),
  probeCredentialVaultAccess: (...args: unknown[]) => mockVaultDeps.probeCredentialVaultAccess(...args),
  getCredentialStore: (agentName = "Slugger") => ({
    get: (...args: unknown[]) => mockVaultDeps.credentialProbeGet(...args),
    getRawSecret: async (domain: string) => {
      const raw = mockVaultDeps.rawSecrets.get(`${agentName}:${domain}`)
      if (raw === undefined) throw new Error(`no credential found for domain "${domain}"`)
      return raw
    },
    store: async (domain: string, data: { username?: string; password: string; notes?: string }) => {
      mockVaultDeps.rawSecrets.set(`${agentName}:${domain}`, data.password)
      mockVaultDeps.storedItems.set(`${agentName}:${domain}`, data)
    },
    list: (...args: unknown[]) => mockVaultDeps.credentialProbeList(...args),
    delete: async () => false,
    isReady: () => true,
  }),
}))

import {
  parseOuroCommand,
  runOuroCli,
  type OuroCliDeps,
} from "../../../heart/daemon/daemon-cli"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { redactCliArgs } from "../../../heart/daemon/cli-arg-redaction"
import * as agentConfigCheck from "../../../heart/daemon/agent-config-check"
import * as sessionActivity from "../../../heart/session-activity"
import { pingProvider } from "../../../heart/provider-ping"
import { buildAgentProviderVisibility, providerVisibilityStatusRows } from "../../../heart/provider-visibility"
import type {
  ProviderCredentialPool,
  ProviderCredentialPoolReadResult,
} from "../../../heart/provider-credentials"
import * as mailroomReader from "../../../mailroom/reader"
import {
  readAgentProviderSelectionFixture,
  writeAgentProviderSelectionFixture,
  type AgentProviderSelectionFixture,
} from "../../helpers/agent-provider-selection"
import * as runtimeCredentials from "../../../heart/runtime-credentials"
import { resetRuntimeCredentialConfigCache } from "../../../heart/runtime-credentials"
import { clearProviderReadinessCache, readProviderLaneReadiness, recordProviderLaneReadiness } from "../../../heart/provider-readiness-cache"
import type { MailroomRegistry } from "../../../mailroom/core"

const NOW = "2026-04-12T20:10:00.000Z"
const mockPingProvider = vi.mocked(pingProvider)
const cleanup: string[] = []

mockPingProvider.mockResolvedValue({ ok: true, message: "ok", attempts: [1] })

function emitTestEvent(testName: string): void {
  emitNervesEvent({
    component: "daemon",
    event: "daemon.test_run",
    message: testName,
    meta: { test: true },
  })
}

function makeTempDir(prefix: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `${prefix}-`))
  cleanup.push(dir)
  return dir
}

function writeJson(filePath: string, value: unknown): void {
  fs.mkdirSync(path.dirname(filePath), { recursive: true })
  fs.writeFileSync(filePath, `${JSON.stringify(value, null, 2)}\n`, "utf-8")
}

function readPendingMessages(
  agentRootPath: string,
  friendId: string,
  channel: string,
  key: string,
): Array<{ content: string }> {
  const pendingDir = path.join(agentRootPath, "state", "pending", friendId, channel, key)
  if (!fs.existsSync(pendingDir)) return []
  return fs.readdirSync(pendingDir)
    .filter((entry) => entry.endsWith(".json"))
    .sort()
    .map((entry) => JSON.parse(fs.readFileSync(path.join(pendingDir, entry), "utf-8")) as { content: string })
}

function expectMailOperationPrivateWake(
  sendCommand: ReturnType<typeof vi.fn>,
  input: {
    operationId: string
    status?: "succeeded" | "failed"
  },
): void {
  const status = input.status ?? "succeeded"
  expect(sendCommand).toHaveBeenCalledWith("/tmp/test-socket", {
    kind: "private.wake",
    agent: "Slugger",
    reason: "mail background operation private attention",
    triggerSource: "mail-background-operation",
    budgetClass: "interactive",
    idempotencyKey: `mail-operation:Slugger:${input.operationId}:${status}`,
    originRefs: [
      { kind: "background-operation", id: input.operationId },
      { kind: "mail-operation", id: "mail.backfill-indexes" },
      { kind: "mail-operation-status", id: status },
    ],
  })
  expect(sendCommand.mock.calls.map((call) => call[1])).not.toContainEqual(expect.objectContaining({ kind: "inner.wake" }))
}

function recentIso(minutesAgo: number): string {
  return new Date(Date.now() - minutesAgo * 60 * 1000).toISOString()
}

function okCredentialPool(agentName: string, pool: ProviderCredentialPool): ProviderCredentialPoolReadResult {
  return {
    ok: true,
    poolPath: `vault:${agentName}:providers/*`,
    pool,
  }
}

function unavailableCredentialPool(agentName: string, error: string): ProviderCredentialPoolReadResult {
  return {
    ok: false,
    reason: "unavailable",
    poolPath: `vault:${agentName}:providers/*`,
    error,
  }
}

function writeProviderCredentialPool(_homeDir: string, pool: ProviderCredentialPool, agentName = "Slugger"): void {
  mockProviderCredentials.pools.set(agentName, okCredentialPool(agentName, pool))
}

function writeUnavailableProviderCredentialPool(agentName: string, error: string): void {
  mockProviderCredentials.pools.set(agentName, unavailableCredentialPool(agentName, error))
}

function writeInvalidProviderCredentialPool(agentName: string, error: string): void {
  mockProviderCredentials.pools.set(agentName, {
    ok: false,
    reason: "invalid",
    poolPath: `vault:${agentName}:providers/*`,
    error,
  })
}

function writeMissingProviderCredentialPool(agentName: string): void {
  mockProviderCredentials.pools.set(agentName, {
    ok: false,
    reason: "missing",
    poolPath: `vault:${agentName}:providers/*`,
    error: "provider credentials have not been loaded from vault",
  })
}

function runtimeConfigSecret(config: Record<string, unknown>, updatedAt = NOW): string {
  return JSON.stringify({
    schemaVersion: 1,
    kind: "runtime-config",
    updatedAt,
    config,
  })
}

function writeRuntimeConfig(agentName: string, config: Record<string, unknown>): void {
  mockVaultDeps.rawSecrets.set(`${agentName}:runtime/config`, runtimeConfigSecret(config))
}

function writeMachineIdentity(homeDir: string, machineId = "machine_unit"): void {
  const dir = path.join(homeDir, ".ouro-cli")
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(path.join(dir, "machine.json"), `${JSON.stringify({
    schemaVersion: 1,
    machineId,
    createdAt: NOW,
    updatedAt: NOW,
    hostnameAliases: ["unit-host"],
  }, null, 2)}\n`, "utf-8")
}

function readRuntimeSecret(agentName: string, itemName = "runtime/config"): { config: Record<string, unknown> } {
  return JSON.parse(mockVaultDeps.rawSecrets.get(`${agentName}:${itemName}`) ?? "{}") as { config: Record<string, unknown> }
}

function readProviderCredentialPool(_homeDir: string, agentName = "Slugger"): ProviderCredentialPoolReadResult {
  return mockProviderCredentials.pools.get(agentName) ?? unavailableCredentialPool(agentName, "provider credentials have not been loaded from vault")
}

function mockJsonResponse(body: unknown, init: { ok?: boolean; status?: number; statusText?: string } = {}): Response {
  return {
    ok: init.ok ?? true,
    status: init.status ?? 200,
    statusText: init.statusText ?? "OK",
    json: async () => body,
  } as Response
}

const HOSTED_MAIL_CONTROL_URL = "https://mail-control.ouro.test"
const HOSTED_MAIL_CONTROL_TOKEN = "hosted-control-secret"
const HOSTED_BLOB_ACCOUNT_URL = "https://stourotest.blob.core.windows.net"
const HOSTED_NATIVE_KEY = "hosted-native-private-key"
const HOSTED_ROTATED_NATIVE_KEY = "hosted-rotated-native-private-key"

function writeHostedWorkSubstrateConfig(agentName: string, mailroom?: Record<string, unknown>): void {
  writeRuntimeConfig(agentName, {
    workSubstrate: {
      mode: "hosted",
      mailControl: {
        url: HOSTED_MAIL_CONTROL_URL,
        token: HOSTED_MAIL_CONTROL_TOKEN,
      },
    },
    ...(mailroom ? { mailroom } : {}),
  })
}

function fetchRequestUrl(input: RequestInfo | URL): string {
  return typeof input === "string"
    ? input
    : input instanceof URL
      ? input.toString()
      : input.url
}

function fetchHeader(init: RequestInit | undefined, key: string): string | undefined {
  const headers = init?.headers
  if (!headers) return undefined
  if (headers instanceof Headers) return headers.get(key) ?? undefined
  if (Array.isArray(headers)) {
    const match = headers.find(([name]) => name.toLowerCase() === key.toLowerCase())
    return match?.[1]
  }
  const record = headers as Record<string, string>
  return record[key] ?? record[key.toLowerCase()] ?? record[key.toUpperCase()]
}

function expectHostedEnsureRequest(
  input: RequestInfo | URL,
  init: RequestInit | undefined,
  expectedBody: Record<string, unknown>,
): void {
  expect(fetchRequestUrl(input)).toBe(`${HOSTED_MAIL_CONTROL_URL}/v1/mailboxes/ensure`)
  expect(init?.method).toBe("POST")
  expect(fetchHeader(init, "authorization")).toBe(`Bearer ${HOSTED_MAIL_CONTROL_TOKEN}`)
  expect(fetchHeader(init, "content-type")).toBe("application/json")
  expect(JSON.parse(String(init?.body))).toEqual(expectedBody)
}

function expectHostedRotateRequest(
  input: RequestInfo | URL,
  init: RequestInit | undefined,
  expectedBody: Record<string, unknown>,
): void {
  expect(fetchRequestUrl(input)).toBe(`${HOSTED_MAIL_CONTROL_URL}/v1/mailboxes/rotate-keys`)
  expect(init?.method).toBe("POST")
  expect(fetchHeader(init, "authorization")).toBe(`Bearer ${HOSTED_MAIL_CONTROL_TOKEN}`)
  expect(fetchHeader(init, "content-type")).toBe("application/json")
  expect(JSON.parse(String(init?.body))).toEqual(expectedBody)
}

function hostedEnsureResponse(overrides: Partial<Record<string, unknown>> = {}): Record<string, unknown> {
  return {
    ok: true,
    mailboxAddress: "slugger@ouro.bot",
    addedMailbox: true,
    generatedPrivateKeys: {
      mail_slugger_native: HOSTED_NATIVE_KEY,
    },
    mailbox: {
      agentId: "slugger",
      mailboxId: "mailbox_slugger",
      canonicalAddress: "slugger@ouro.bot",
      keyId: "mail_slugger_native",
      defaultPlacement: "screener",
    },
    publicRegistry: {
      kind: "azure-blob",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      container: "mailroom",
      blob: "registry/mailroom.json",
      domain: "ouro.bot",
      revision: "1:1:777",
    },
    blobStore: {
      kind: "azure-blob",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      container: "mailroom",
    },
    ...overrides,
  }
}

function hostedRotateResponse(overrides: Partial<Record<string, unknown>> = {}): Record<string, unknown> {
  return hostedEnsureResponse({
    addedMailbox: false,
    rotatedMailbox: true,
    generatedPrivateKeys: {
      mail_slugger_native_rotated: HOSTED_ROTATED_NATIVE_KEY,
    },
    mailbox: {
      agentId: "slugger",
      mailboxId: "mailbox_slugger",
      canonicalAddress: "slugger@ouro.bot",
      keyId: "mail_slugger_native_rotated",
      defaultPlacement: "screener",
    },
    publicRegistry: {
      kind: "azure-blob",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      container: "mailroom",
      blob: "registry/mailroom.json",
      domain: "ouro.bot",
      revision: "1:1:900",
    },
    ...overrides,
  })
}

function installDefaultCapabilityFetchMock(): void {
  fetchMock.mockReset()
  fetchMock.mockImplementation(async (input: RequestInfo | URL) => {
    const url = typeof input === "string"
      ? input
      : input instanceof URL
        ? input.toString()
        : input.url
    if (url.includes("api.perplexity.ai")) {
      return mockJsonResponse({
        results: [{ title: "ping", url: "https://example.com/ping", snippet: "pong" }],
      })
    }
    if (url.includes("api.openai.com/v1/embeddings")) {
      return mockJsonResponse({
        data: [{ embedding: [0.1, 0.2, 0.3] }],
      })
    }
    throw new Error(`unexpected fetch: ${url}`)
  })
}

function makeCliDeps(homeDir: string, bundlesRoot: string, overrides: Partial<OuroCliDeps> = {}): OuroCliDeps {
  const output: string[] = []
  return {
    socketPath: "/tmp/test-socket",
    sendCommand: async () => ({ ok: true, summary: "" }),
    startDaemonProcess: async () => ({ pid: null }),
    writeStdout: (text: string) => output.push(text),
    checkSocketAlive: async () => false,
    cleanupStaleSocket: () => {},
    fallbackPendingMessage: () => "",
    // Hosted key assertion reads the public registry blob. Default it to a
    // failure so no test reaches Azure; tests that care inject a fixture.
    readMailroomRegistry: async () => {
      throw new Error("test: hosted registry read not stubbed")
    },
    setupBlueBubblesHost: async ({ bridgeUsername }) => ({
      summary: "host: test native lifecycle verified",
      bridgeUsername,
      bridgeUid: 501,
      bridgeHomeDir: `/Users/${bridgeUsername}`,
    }),
    ...({
      reconcileBlueBubblesWebhook: async (input: { listenerReady: boolean }) => input.listenerReady
        ? { ok: true, state: "exact", changed: false, ownedCount: 1, exactCount: 1, detail: "one exact Ouro-owned BlueBubbles webhook is registered" }
        : { ok: false, state: "listener-not-ready", changed: false, ownedCount: 0, exactCount: 0, detail: "the local BlueBubbles listener is not ready" },
    } as unknown as Partial<OuroCliDeps>),
    bundlesRoot,
    homeDir,
    ...overrides,
    _output: output,
  } as OuroCliDeps & { _output: string[] }
}

function joinedPrompt(prompts: string[]): string {
  return prompts.join("\n")
}

function stripAnsi(text: string): string {
  return text.replace(/\x1b\[[0-9;]*m/g, "")
}

function expectConnectStatus(prompt: string, option: number, name: string, status: string): void {
  const symbol = status === "ready" || status === "attached"
    ? "●"
    : status === "not attached"
      ? "◌"
      : "◆"
  const plain = stripAnsi(prompt)
  expect(plain).toContain(`${option}. ${name}`)
  expect(plain).toContain(`${symbol} ${status}`)
}

function writeAgentConfig(bundlesRoot: string, agentName: string): void {
  const agentRoot = path.join(bundlesRoot, `${agentName}.ouro`)
  fs.mkdirSync(agentRoot, { recursive: true })
  fs.writeFileSync(path.join(agentRoot, "agent.json"), `${JSON.stringify({
    version: 2,
    enabled: true,
    provider: "anthropic",
    humanFacing: { provider: "anthropic", model: "claude-opus-4-6" },
    agentFacing: { provider: "anthropic", model: "claude-opus-4-6" },
    phrases: { thinking: ["working"], tool: ["running tool"], followup: ["processing"] },
    context: { maxTokens: 80000, contextMargin: 20 },
  }, null, 2)}\n`, "utf-8")
}

function updateAgentConfig(bundlesRoot: string, agentName: string, update: (config: Record<string, unknown>) => void): void {
  const configPath = path.join(agentRoot(bundlesRoot, agentName), "agent.json")
  const config = JSON.parse(fs.readFileSync(configPath, "utf-8")) as Record<string, unknown>
  update(config)
  fs.writeFileSync(configPath, `${JSON.stringify(config, null, 2)}\n`, "utf-8")
}

function initBundleGit(bundleRoot: string): void {
  execFileSync("git", ["init"], { cwd: bundleRoot, stdio: "pipe" })
  execFileSync("git", ["config", "user.email", "test@example.com"], { cwd: bundleRoot, stdio: "pipe" })
  execFileSync("git", ["config", "user.name", "Ouro Test"], { cwd: bundleRoot, stdio: "pipe" })
  execFileSync("git", ["add", "agent.json"], { cwd: bundleRoot, stdio: "pipe" })
  execFileSync("git", ["commit", "-m", "initial bundle"], { cwd: bundleRoot, stdio: "pipe" })
}

function agentRoot(bundlesRoot: string, agentName: string): string {
  return path.join(bundlesRoot, `${agentName}.ouro`)
}

function agentProviderSelection(overrides: Partial<AgentProviderSelectionFixture> = {}): AgentProviderSelectionFixture {
  const base: AgentProviderSelectionFixture = {
    schemaVersion: 1,
    machineId: "machine_test",
    updatedAt: NOW,
    lanes: {
      outward: {
        provider: "anthropic",
        model: "claude-opus-4-6",
        source: "bootstrap",
        updatedAt: NOW,
      },
      inner: {
        provider: "anthropic",
        model: "claude-opus-4-6",
        source: "bootstrap",
        updatedAt: NOW,
      },
    },
    readiness: {},
  }
  return { ...base, ...overrides }
}

function daemonStatusData(
  agentName: string,
  status: "running" | "starting" | "stopped" | "crashed" = "running",
  overrides: Partial<{
    worker: string
    autoStart: boolean
    pid: number | null
    startedAt: string | null
    errorReason: string | null
    fixHint: string | null
  }> = {},
): Record<string, unknown> {
  return {
    overview: {
      daemon: "running",
      health: status === "running" ? "ok" : "warn",
      socketPath: "/tmp/test-socket",
      version: "0.1.0-alpha.test",
      lastUpdated: NOW,
      repoRoot: "/tmp/test-repo",
      configFingerprint: "cfg_test",
      workerCount: 1,
      senseCount: 0,
      entryPath: "/tmp/daemon-entry.js",
      mode: "production",
    },
    workers: [{
      agent: agentName,
      worker: overrides.worker ?? "private-runtime",
      autoStart: overrides.autoStart ?? true,
      status,
      pid: overrides.pid ?? 4242,
      restartCount: 0,
      startedAt: overrides.startedAt ?? NOW,
      lastExitCode: null,
      lastSignal: null,
      errorReason: overrides.errorReason ?? null,
      fixHint: overrides.fixHint ?? null,
    }],
    senses: [],
    sync: [],
    agents: [{ name: agentName, enabled: true }],
    providers: [],
  }
}

function credentialPool(overrides: Partial<ProviderCredentialPool> = {}): ProviderCredentialPool {
  const base: ProviderCredentialPool = {
    schemaVersion: 1,
    updatedAt: NOW,
    providers: {
      minimax: {
        provider: "minimax",
        revision: "cred_minimax_1",
        updatedAt: NOW,
        credentials: { apiKey: "minimax-secret" },
        config: {},
        provenance: {
          source: "auth-flow",
          updatedAt: NOW,
        },
      },
      anthropic: {
        provider: "anthropic",
        revision: "cred_anthropic_1",
        updatedAt: NOW,
        credentials: { setupToken: "anthropic-secret" },
        config: {},
        provenance: {
          source: "manual",
          updatedAt: NOW,
        },
      },
    },
  }
  return { ...base, ...overrides }
}

function readAgentConfig(bundlesRoot: string, agentName: string): Record<string, unknown> {
  return JSON.parse(fs.readFileSync(path.join(agentRoot(bundlesRoot, agentName), "agent.json"), "utf-8")) as Record<string, unknown>
}

function writeAgentVaultLocator(
  bundlesRoot: string,
  agentName: string,
  vault: { email: string; serverUrl: string },
): void {
  const agentConfigPath = path.join(bundlesRoot, `${agentName}.ouro`, "agent.json")
  const agentConfig = JSON.parse(fs.readFileSync(agentConfigPath, "utf-8")) as Record<string, unknown>
  fs.writeFileSync(agentConfigPath, `${JSON.stringify({ ...agentConfig, vault }, null, 2)}\n`, "utf-8")
}

beforeEach(() => {
  installDefaultCapabilityFetchMock()
})

afterEach(() => {
  installDefaultCapabilityFetchMock()
  mockPingProvider.mockReset()
  mockPingProvider.mockResolvedValue({ ok: true, message: "ok", attempts: [1] })
  mockProviderCredentials.pools.clear()
  mockProviderCredentials.refreshProviderCredentialPool.mockClear()
  mockProviderCredentials.readProviderCredentialPool.mockClear()
  mockVaultDeps.createVaultAccount.mockReset()
  mockVaultDeps.createVaultAccount.mockResolvedValue({ success: true })
  mockVaultDeps.resolveVaultUnlockStore.mockClear()
  mockVaultDeps.storeVaultUnlockSecret.mockReset()
  mockVaultDeps.storeVaultUnlockSecret.mockReturnValue({ kind: "plaintext-file", secure: false, location: "/tmp/ouro-unlock" })
  mockVaultDeps.getVaultUnlockStatus.mockReset()
  mockVaultDeps.getVaultUnlockStatus.mockReturnValue({
    configured: true,
    stored: false,
    store: { kind: "plaintext-file", secure: false, location: "/tmp/ouro-unlock" },
    fix: "run ouro vault unlock",
  })
  mockVaultDeps.resetCredentialStore.mockClear()
  mockVaultDeps.probeCredentialVaultAccess.mockReset()
  mockVaultDeps.probeCredentialVaultAccess.mockResolvedValue(undefined)
  mockVaultDeps.credentialProbeGet.mockReset()
  mockVaultDeps.credentialProbeGet.mockResolvedValue(null)
  mockVaultDeps.credentialProbeList.mockReset()
  mockVaultDeps.credentialProbeList.mockResolvedValue([])
  mockVaultDeps.rawSecrets.clear()
  mockVaultDeps.storedItems.clear()
  resetRuntimeCredentialConfigCache()
  clearProviderReadinessCache()
  while (cleanup.length > 0) {
    const entry = cleanup.pop()
    if (!entry) continue
    fs.rmSync(entry, { recursive: true, force: true })
  }
})

describe("provider CLI command parsing", () => {
  it("parses ouro use with lane vocabulary and force", () => {
    emitTestEvent("provider cli parse use lane force")

    expect(parseOuroCommand([
      "use",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
    ])).toEqual({
      kind: "provider.use",
      lane: "inner",
      provider: "minimax",
      model: "MiniMax-M2.5",
    })

    expect(parseOuroCommand([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
      "--force",
    ])).toEqual({
      kind: "provider.use",
      agent: "Slugger",
      lane: "inner",
      provider: "minimax",
      model: "MiniMax-M2.5",
      force: true,
    })
  })

  it("parses ouro repair with optional agent", () => {
    emitTestEvent("provider cli parse repair")

    expect(parseOuroCommand(["repair"])).toEqual({ kind: "repair" })
    expect(parseOuroCommand(["repair", "--agent", "Slugger"])).toEqual({
      kind: "repair",
      agent: "Slugger",
    })
    expect(() => parseOuroCommand(["repair", "slugger"])).toThrow("Usage: ouro repair [--agent <name>]")
  })

  it("maps legacy facing flags to provider lanes", () => {
    emitTestEvent("provider cli parse legacy facing")

    expect(parseOuroCommand([
      "use",
      "--agent",
      "Slugger",
      "--facing",
      "human",
      "--provider",
      "anthropic",
      "--model",
      "claude-opus-4-6",
    ])).toEqual({
      kind: "provider.use",
      agent: "Slugger",
      lane: "outward",
      provider: "anthropic",
      model: "claude-opus-4-6",
      legacyFacing: "human",
    })

    expect(parseOuroCommand([
      "use",
      "--agent",
      "Slugger",
      "--facing",
      "agent",
      "--provider",
      "anthropic",
      "--model",
      "claude-opus-4-6",
    ])).toEqual({
      kind: "provider.use",
      agent: "Slugger",
      lane: "inner",
      provider: "anthropic",
      model: "claude-opus-4-6",
      legacyFacing: "agent",
    })
  })

  it("parses check and provider status commands without breaking daemon status", () => {
    emitTestEvent("provider cli parse check status")

    expect(parseOuroCommand(["status"])).toEqual({ kind: "daemon.status" })
    expect(parseOuroCommand(["status", "--agent", "Slugger"])).toEqual({
      kind: "provider.status",
      agent: "Slugger",
    })
    expect(parseOuroCommand(["check", "--agent", "Slugger", "--lane", "outward"])).toEqual({
      kind: "provider.check",
      agent: "Slugger",
      lane: "outward",
    })
    expect(parseOuroCommand(["check", "--agent", "Slugger", "--facing", "agent"])).toEqual({
      kind: "provider.check",
      agent: "Slugger",
      lane: "inner",
      legacyFacing: "agent",
    })
    expect(parseOuroCommand(["check", "--agent", "Slugger", "--facing", "human"])).toEqual({
      kind: "provider.check",
      agent: "Slugger",
      lane: "outward",
      legacyFacing: "human",
    })
    expect(() => parseOuroCommand(["check", "--agent", "Slugger", "--facing", "both"])).toThrow("--facing must be 'human' or 'agent'")
    expect(parseOuroCommand(["check", "--lane", "inner"])).toEqual({
      kind: "provider.check",
      lane: "inner",
    })
  })

  it("parses provider refresh and vault lifecycle commands", () => {
    emitTestEvent("provider cli parse refresh vault")

    expect(parseOuroCommand(["provider", "refresh", "--agent", "Slugger"])).toEqual({
      kind: "provider.refresh",
      agent: "Slugger",
    })
    expect(parseOuroCommand(["provider", "refresh"])).toEqual({
      kind: "provider.refresh",
    })
    expect(() => parseOuroCommand(["provider", "refresh", "--agent", "Slugger", "--extra"]))
      .toThrow("ouro provider refresh [--agent <name>]")

    expect(parseOuroCommand([
      "vault",
      "create",
      "--agent",
      "Slugger",
      "--email",
      "operator@example.com",
      "--server",
      "https://vault.example.com",
      "--store",
      "plaintext-file",
      "--generate-unlock-secret",
    ])).toEqual({
      kind: "vault.create",
      agent: "Slugger",
      email: "operator@example.com",
      serverUrl: "https://vault.example.com",
      store: "plaintext-file",
      generateUnlockSecret: true,
    })
    expect(parseOuroCommand([
      "vault",
      "create",
      "--email",
      "operator@example.com",
    ])).toEqual({
      kind: "vault.create",
      email: "operator@example.com",
    })
    expect(parseOuroCommand([
      "vault",
      "replace",
      "--agent",
      "Slugger",
      "--email",
      "slugger+replacement@example.com",
      "--server",
      "https://vault.example.com",
      "--store",
      "plaintext-file",
      "--generate-unlock-secret",
    ])).toEqual({
      kind: "vault.replace",
      agent: "Slugger",
      email: "slugger+replacement@example.com",
      serverUrl: "https://vault.example.com",
      store: "plaintext-file",
      generateUnlockSecret: true,
    })
    expect(parseOuroCommand(["vault", "replace", "--agent", "Slugger"])).toEqual({
      kind: "vault.replace",
      agent: "Slugger",
    })
    expect(parseOuroCommand(["vault", "replace"])).toEqual({
      kind: "vault.replace",
    })
    for (const sub of ["create", "replace", "unlock"] as const) {
      expect(parseOuroCommand(["vault", sub, "--secret-file", "/dev/stdin"])).toEqual({ kind: `vault.${sub}`, secretFile: "/dev/stdin" })
    }
    expect(parseOuroCommand(["vault", "recover", "--from", "/tmp/x.json", "--secret-file", "/dev/fd/3"])).toEqual({ kind: "vault.recover", sources: ["/tmp/x.json"], secretFile: "/dev/fd/3" })
    for (const args of [["vault", "unlock", "--secret-file"], ["vault", "unlock", "--secret-file", "--store"], ["vault", "unlock", "--secret-file", "/a", "--secret-file", "/b"]]) {
      expect(() => parseOuroCommand(args), args.join(" ")).toThrow("--secret-file requires one path")
    }
    expect(() => parseOuroCommand(["vault", "status", "--secret-file", "/a"])).toThrow("Usage: ouro vault")
    expect(() => parseOuroCommand(["vault", "replace", "--agent", "Slugger", "--from", "/tmp/legacy-secrets.json"]))
      .toThrow("--from is only valid")
    expect(parseOuroCommand([
      "vault",
      "recover",
      "--agent",
      "Slugger",
      "--from",
      "/tmp/legacy-secrets.json",
      "--from",
      "/tmp/provider-pool.json",
      "--email",
      "slugger+recovered@example.com",
      "--server",
      "https://vault.example.com",
      "--store",
      "plaintext-file",
      "--generate-unlock-secret",
    ])).toEqual({
      kind: "vault.recover",
      agent: "Slugger",
      sources: ["/tmp/legacy-secrets.json", "/tmp/provider-pool.json"],
      email: "slugger+recovered@example.com",
      serverUrl: "https://vault.example.com",
      store: "plaintext-file",
      generateUnlockSecret: true,
    })
    expect(() => parseOuroCommand(["vault", "recover", "--agent", "Slugger"]))
      .toThrow("ouro vault recover")
    expect(() => parseOuroCommand(["vault", "recover", "--agent", "Slugger", "--from"]))
      .toThrow("ouro vault recover")
    expect(parseOuroCommand(["vault", "recover", "--agent", "Slugger", "--from", "/tmp/legacy-secrets.json"])).toEqual({
      kind: "vault.recover",
      agent: "Slugger",
      sources: ["/tmp/legacy-secrets.json"],
    })
    expect(parseOuroCommand(["vault", "recover", "--from", "/tmp/legacy-secrets.json"])).toEqual({
      kind: "vault.recover",
      sources: ["/tmp/legacy-secrets.json"],
    })
    expect(parseOuroCommand(["vault", "unlock", "--agent", "Slugger", "--store", "auto"])).toEqual({
      kind: "vault.unlock",
      agent: "Slugger",
      store: "auto",
    })
    expect(parseOuroCommand(["vault", "unlock", "--agent", "Slugger", "--store", "macos-keychain"])).toEqual({
      kind: "vault.unlock",
      agent: "Slugger",
      store: "macos-keychain",
    })
    expect(parseOuroCommand(["vault", "unlock", "--agent", "Slugger", "--store", "windows-dpapi"])).toEqual({
      kind: "vault.unlock",
      agent: "Slugger",
      store: "windows-dpapi",
    })
    expect(parseOuroCommand(["vault", "unlock", "--agent", "Slugger", "--store", "linux-secret-service"])).toEqual({
      kind: "vault.unlock",
      agent: "Slugger",
      store: "linux-secret-service",
    })
    expect(parseOuroCommand(["vault", "unlock", "--store", "auto"])).toEqual({
      kind: "vault.unlock",
      store: "auto",
    })
    expect(parseOuroCommand(["vault", "status", "--agent", "Slugger"])).toEqual({
      kind: "vault.status",
      agent: "Slugger",
    })
    expect(parseOuroCommand(["vault", "status"])).toEqual({
      kind: "vault.status",
    })
    expect(parseOuroCommand(["vault", "status", "--agent", "Slugger", "--store", "plaintext-file"])).toEqual({
      kind: "vault.status",
      agent: "Slugger",
      store: "plaintext-file",
    })
    expect(parseOuroCommand(["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles.password"])).toEqual({
      kind: "vault.config.set",
      agent: "Slugger",
      key: "bluebubbles.password",
    })
    expect(parseOuroCommand(["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles.password", "--scope", "machine"])).toEqual({
      kind: "vault.config.set",
      agent: "Slugger",
      key: "bluebubbles.password",
      scope: "machine",
    })
    expect(parseOuroCommand(["vault", "config", "set", "--agent", "sanctuary", "--key", "unraidReadApiKey", "--value-file", "/dev/stdin", "--scope", "machine"])).toEqual({
      kind: "vault.config.set",
      agent: "sanctuary",
      key: "unraidReadApiKey",
      valueFile: "/dev/stdin",
      scope: "machine",
    })
    expect(() => parseOuroCommand(["vault", "config", "set", "--key", "a.b", "--value", "x", "--value-file", "/k"])).toThrow("not both")
    expect(() => parseOuroCommand(["vault", "config", "set", "--key", "a.b", "--value-file"])).toThrow("needs a path")
    expect(() => parseOuroCommand(["vault", "config", "status", "--value-file", "/k"])).toThrow("Usage: ouro vault config status")
    expect(parseOuroCommand(["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles.password", "--value", "secret"])).toEqual({
      kind: "vault.config.set",
      agent: "Slugger",
      key: "bluebubbles.password",
      value: "secret",
    })
    expect(parseOuroCommand(["vault", "config", "set", "--key", "bluebubbles.password", "--value", "secret"])).toEqual({
      kind: "vault.config.set",
      key: "bluebubbles.password",
      value: "secret",
    })
    expect(parseOuroCommand(["vault", "config", "status", "--agent", "Slugger"])).toEqual({
      kind: "vault.config.status",
      agent: "Slugger",
    })
    expect(parseOuroCommand(["vault", "config", "status"])).toEqual({
      kind: "vault.config.status",
    })
    expect(parseOuroCommand(["vault", "config", "status", "--agent", "Slugger", "--scope", "all"])).toEqual({
      kind: "vault.config.status",
      agent: "Slugger",
      scope: "all",
    })
    expect(parseOuroCommand([
      "vault", "item", "set",
      "--agent", "Slugger",
      "--item", "ops/porkbun/owner@example.test",
      "--template", "porkbun-api",
      "--note", "human context",
    ])).toEqual({
      kind: "vault.item.set",
      agent: "Slugger",
      item: "ops/porkbun/owner@example.test",
      template: "porkbun-api",
      note: "human context",
    })
    expect(parseOuroCommand([
      "vault", "item", "set",
      "--agent", "Slugger",
      "--item", "ops/custom/service",
      "--secret-field", "apiKey",
      "--secret-field", "secretApiKey",
      "--public-field", "account=owner@example.test",
    ])).toEqual({
      kind: "vault.item.set",
      agent: "Slugger",
      item: "ops/custom/service",
      secretFields: ["apiKey", "secretApiKey"],
      publicFields: ["account=owner@example.test"],
    })
    expect(parseOuroCommand(["vault", "item", "status", "--agent", "Slugger", "--item", "ops/custom/service"])).toEqual({
      kind: "vault.item.status",
      agent: "Slugger",
      item: "ops/custom/service",
    })
    expect(parseOuroCommand(["vault", "item", "status", "--item", "ops/custom/service"])).toEqual({
      kind: "vault.item.status",
      item: "ops/custom/service",
    })
    expect(parseOuroCommand(["vault", "item", "list", "--agent", "Slugger", "--prefix", "ops/"])).toEqual({
      kind: "vault.item.list",
      agent: "Slugger",
      prefix: "ops/",
    })
    expect(parseOuroCommand(["vault", "item", "list"])).toEqual({
      kind: "vault.item.list",
    })
    expect(parseOuroCommand(["vault", "item", "set", "--item", "ops/custom/service", "--secret-field", "apiKey"])).toEqual({
      kind: "vault.item.set",
      item: "ops/custom/service",
      secretFields: ["apiKey"],
    })
    expect(parseOuroCommand(["vault", "item", "set", "--item", "ops/custom/service", "--secret-field", "apiKey", "--note"])).toEqual({
      kind: "vault.item.set",
      item: "ops/custom/service",
      secretFields: ["apiKey"],
      note: "",
    })
    expect(() => parseOuroCommand(["vault", "item", "delete"])).toThrow("ouro vault item set|status|list")
    expect(() => parseOuroCommand(["vault", "item", "status"])).toThrow("ouro vault item status")
    expect(() => parseOuroCommand(["vault", "item", "set", "--item", "/ops/service", "--secret-field", "apiKey"]))
      .toThrow("Vault item name/path")
    expect(() => parseOuroCommand(["vault", "item", "list", "--prefix"]))
      .toThrow("Vault item prefix")
    expect(() => parseOuroCommand(["vault", "item", "list", "--prefix", ""]))
      .toThrow("Vault item prefix")
    expect(() => parseOuroCommand(["vault", "item", "list", "--prefix", "ops\tbad"]))
      .toThrow("Vault item prefix")
    expect(() => parseOuroCommand(["vault", "item", "list", "--prefix", "/ops"]))
      .toThrow("Vault item prefix")
    expect(() => parseOuroCommand(["vault", "item", "set", "--item", "ops/service", "--template", "aws"]))
      .toThrow("vault item --template")
    expect(() => parseOuroCommand(["vault", "item", "set", "--item", "ops/service", "--secret-field", "bad=field"]))
      .toThrow("Vault item field names")
    expect(() => parseOuroCommand(["vault", "item", "set", "--item", "ops/service", "--secret-field", "apiKey", "--public-field"]))
      .toThrow("vault item --public-field")
    expect(() => parseOuroCommand(["vault", "item", "set", "--item", "ops/service", "--secret-field", "apiKey", "--public-field", "bad"]))
      .toThrow("vault item --public-field")
    expect(() => parseOuroCommand(["vault", "item", "set", "--item", "ops/service", "--secret-field", "apiKey", "--public-field", "account="]))
      .toThrow("vault item --public-field")
    expect(() => parseOuroCommand(["vault", "item", "set", "--item", "ops/service", "--secret-field", "apiKey", "--bad"]))
      .toThrow("Usage: ouro vault item set")
    expect(() => parseOuroCommand(["vault", "item", "set", "--item", "ops/service"]))
      .toThrow("requires --secret-field")
    expect(parseOuroCommand(["vault", "ops", "porkbun", "set", "--agent", "Slugger", "--account", "owner@example.test"])).toEqual({
      kind: "vault.item.set",
      agent: "Slugger",
      item: "ops/registrars/porkbun/accounts/owner@example.test",
      template: "porkbun-api",
      compatibilityAlias: "vault ops porkbun",
    })
    expect(parseOuroCommand(["vault", "ops", "porkbun", "set", "--account", "owner@example.test"])).toEqual({
      kind: "vault.item.set",
      item: "ops/registrars/porkbun/accounts/owner@example.test",
      template: "porkbun-api",
      compatibilityAlias: "vault ops porkbun",
    })
    expect(parseOuroCommand(["vault", "ops", "porkbun", "status", "--agent", "Slugger", "--account", "owner@example.test"])).toEqual({
      kind: "vault.item.status",
      agent: "Slugger",
      item: "ops/registrars/porkbun/accounts/owner@example.test",
      compatibilityAlias: "vault ops porkbun",
    })
    expect(parseOuroCommand(["vault", "ops", "porkbun", "status", "--account", "owner@example.test"])).toEqual({
      kind: "vault.item.status",
      item: "ops/registrars/porkbun/accounts/owner@example.test",
      compatibilityAlias: "vault ops porkbun",
    })
    expect(parseOuroCommand(["vault", "ops", "porkbun", "status"])).toEqual({
      kind: "vault.item.list",
      prefix: "ops/registrars/porkbun/accounts",
      compatibilityAlias: "vault ops porkbun",
    })
    expect(() => parseOuroCommand(["vault", "config", "status", "--agent", "Slugger", "--key", "bluebubbles.password"]))
      .toThrow("ouro vault config status")
    expect(() => parseOuroCommand(["vault", "config", "set", "--agent", "Slugger"]))
      .toThrow("ouro vault config set")
    expect(() => parseOuroCommand(["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles.password", "--bad"]))
      .toThrow("ouro vault config set")
    expect(() => parseOuroCommand(["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles.password", "--scope", "planet"]))
      .toThrow("vault config --scope")
    expect(() => parseOuroCommand(["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles.password", "--scope", "all"]))
      .toThrow("scope all is only valid for status")
    expect(() => parseOuroCommand(["vault", "config", "delete", "--agent", "Slugger"]))
      .toThrow("ouro vault config set")
    expect(() => parseOuroCommand(["vault", "ops", "porkbun", "set", "--agent", "Slugger"]))
      .toThrow("ouro vault ops porkbun set")
    expect(() => parseOuroCommand(["vault", "ops", "porkbun", "set", "--agent", "Slugger", "--account", "owner/example.test"]))
      .toThrow("Porkbun account")
    expect(() => parseOuroCommand(["vault", "ops", "porkbun", "status", "--account"]))
      .toThrow("Porkbun account")
    expect(() => parseOuroCommand(["vault", "ops", "dnsimple", "set", "--agent", "Slugger"]))
      .toThrow("ouro vault ops porkbun")
    expect(() => parseOuroCommand(["vault", "ops", "porkbun", "delete", "--agent", "Slugger"]))
      .toThrow("ouro vault ops porkbun")
    expect(() => parseOuroCommand(["vault", "ops", "porkbun", "status", "--bad"]))
      .toThrow("ouro vault ops porkbun status")
    expect(() => parseOuroCommand(["vault", "unlock", "--agent", "Slugger", "--store", "bad"]))
      .toThrow("vault --store")
    expect(() => parseOuroCommand(["vault", "unlock", "--agent", "Slugger", "--bad"]))
      .toThrow("ouro vault create|replace|recover|unlock|status [--agent <name>]")
    expect(() => parseOuroCommand(["vault", "delete", "--agent", "Slugger"]))
      .toThrow("ouro vault create|replace|recover|unlock|status [--agent <name>]")
  })

  it("parses DNS workflow commands as binding-backed operations", () => {
    emitTestEvent("provider cli parse dns workflow")
    const bindingPath = "infra/dns/ouro.bot.binding.json"

    expect(parseOuroCommand(["dns", "backup", "--agent", "Slugger", "--binding", bindingPath, "--output", "/tmp/dns-backup.json"])).toEqual({
      kind: "dns.workflow",
      action: "backup",
      agent: "Slugger",
      bindingPath,
      outputPath: "/tmp/dns-backup.json",
    })
    expect(parseOuroCommand(["dns", "plan", "--agent", "Slugger", "--binding", bindingPath])).toEqual({
      kind: "dns.workflow",
      action: "plan",
      agent: "Slugger",
      bindingPath,
    })
    expect(parseOuroCommand(["dns", "apply", "--agent", "Slugger", "--binding", bindingPath, "--yes"])).toEqual({
      kind: "dns.workflow",
      action: "apply",
      agent: "Slugger",
      bindingPath,
      yes: true,
    })
    expect(parseOuroCommand(["dns", "verify", "--binding", bindingPath])).toEqual({
      kind: "dns.workflow",
      action: "verify",
      bindingPath,
    })
    expect(parseOuroCommand(["dns", "certificate", "--agent", "Slugger", "--binding", bindingPath, "--output", "/tmp/dns-cert.json"])).toEqual({
      kind: "dns.workflow",
      action: "certificate",
      agent: "Slugger",
      bindingPath,
      outputPath: "/tmp/dns-cert.json",
    })
    expect(parseOuroCommand(["dns", "rollback", "--binding", bindingPath, "--backup", "/tmp/dns-backup.json", "--yes"])).toEqual({
      kind: "dns.workflow",
      action: "rollback",
      bindingPath,
      backupPath: "/tmp/dns-backup.json",
      yes: true,
    })

    expect(() => parseOuroCommand(["dns", "apply", "--agent", "Slugger", "--binding", bindingPath]))
      .toThrow("dns apply requires --yes after a reviewed dry-run")
    expect(() => parseOuroCommand(["dns", "list", "--agent", "Slugger", "--binding", bindingPath]))
      .toThrow("Usage: ouro dns backup|plan|apply|verify|rollback|certificate")
    expect(() => parseOuroCommand(["dns", "plan", "--agent", "Slugger"]))
      .toThrow("Usage: ouro dns plan [--agent <name>] --binding <path>")
    expect(() => parseOuroCommand(["dns", "plan", "--agent", "Slugger", "--binding"]))
      .toThrow("dns --binding must be a non-empty path without control characters")
    expect(() => parseOuroCommand(["dns", "plan", "--agent", "Slugger", "--binding", " \t"]))
      .toThrow("dns --binding must be a non-empty path without control characters")
    expect(() => parseOuroCommand(["dns", "rollback", "--agent", "Slugger", "--binding", bindingPath]))
      .toThrow("dns rollback requires --backup <path>")
    expect(() => parseOuroCommand(["dns", "rollback", "--agent", "Slugger", "--binding", bindingPath, "--backup", "/tmp/dns-backup.json"]))
      .toThrow("dns rollback requires --yes after choosing a backup")
    expect(() => parseOuroCommand(["dns", "plan", "--agent", "Slugger", "--binding", bindingPath, "--bad"]))
      .toThrow("Usage: ouro dns plan [--agent <name>] --binding <path>")
    expect(() => parseOuroCommand(["dns", "plan", "--agent", "Slugger", "--binding", bindingPath, "--credential-item", "ops/registrars/porkbun/accounts/owner@example.test"]))
      .toThrow("credential item belongs in the DNS workflow binding")
  })

  it("parses connect commands for guided integration onboarding", () => {
    emitTestEvent("provider cli parse connect")

    expect(parseOuroCommand(["connect"])).toEqual({
      kind: "connect",
    })
    expect(parseOuroCommand(["connect", "--agent", "Slugger"])).toEqual({
      kind: "connect",
      agent: "Slugger",
    })
    expect(parseOuroCommand(["connect", "perplexity"])).toEqual({
      kind: "connect",
      target: "perplexity",
    })
    expect(parseOuroCommand(["connect", "perplexity", "--agent", "Slugger"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "perplexity",
    })
    expect(parseOuroCommand(["connect", "--agent", "Slugger", "perplexity-search"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "perplexity",
    })
    expect(parseOuroCommand(["connect", "providers", "--agent", "Slugger"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "providers",
    })
    expect(parseOuroCommand(["connect", "embeddings", "--agent", "Slugger"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "embeddings",
    })
    expect(parseOuroCommand(["connect", "teams", "--agent", "Slugger"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "teams",
    })
    expect(parseOuroCommand(["connect", "bluebubbles", "--agent", "Slugger"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "bluebubbles",
    })
    expect(parseOuroCommand(["connect", "mail", "--agent", "Slugger"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "mail",
    })
    expect(parseOuroCommand(["connect", "voice", "--agent", "Slugger"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "voice",
    })
    expect(parseOuroCommand(["connect", "telegram", "--agent", "Slugger"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "telegram",
    })
    expect(parseOuroCommand(["connect", "audio", "--agent", "Slugger"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "voice",
    })
    expect(parseOuroCommand(["connect", "terminal-workbench", "--agent", "Slugger"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "workbench",
    })
    expect(parseOuroCommand(["connect", "mail", "--agent", "Slugger", "--rotate-missing-mail-keys"])).toEqual({
      kind: "connect",
      agent: "Slugger",
      target: "mail",
      rotateMissingMailKeys: true,
    })
    expect(parseOuroCommand(["mail", "backfill-indexes", "--agent", "Slugger"])).toEqual({
      kind: "mail.backfill-indexes",
      agent: "Slugger",
    })
    expect(parseOuroCommand(["mail", "backfill-indexes", "--foreground", "--operation-id", "op-456"])).toEqual({
      kind: "mail.backfill-indexes",
      foreground: true,
      operationId: "op-456",
    })
    expect(parseOuroCommand(["mail", "backfill-indexes"])).toEqual({
      kind: "mail.backfill-indexes",
    })
    expect(parseOuroCommand(["mail", "sync-cache", "--agent", "Slugger"])).toEqual({
      kind: "mail.sync-cache",
      agent: "Slugger",
    })
    expect(parseOuroCommand(["account", "ensure", "--agent", "Slugger"])).toEqual({
      kind: "account.ensure",
      agent: "Slugger",
    })
    expect(parseOuroCommand(["account", "ensure", "--agent", "Slugger", "--rotate-missing-mail-keys"])).toEqual({
      kind: "account.ensure",
      agent: "Slugger",
      rotateMissingMailKeys: true,
    })
    expect(parseOuroCommand(["account", "ensure"])).toEqual({
      kind: "account.ensure",
    })
    expect(() => parseOuroCommand(["connect", "perplexity", "bluebubbles", "--agent", "Slugger"])).toThrow("providers|search|perplexity|embeddings|teams|imessage|mail|voice|a2a|telegram|workbench")
    expect(() => parseOuroCommand(["connect", "unknown", "--agent", "Slugger"])).toThrow("providers|search|perplexity|embeddings|teams|imessage|mail|voice|a2a|telegram|workbench")
    expect(() => parseOuroCommand(["connect", "teams", "--agent", "Slugger", "--rotate-missing-mail-keys"])).toThrow("--rotate-missing-mail-keys requires `ouro connect mail`.")
    expect(() => parseOuroCommand(["connect", "mail", "--agent", "Slugger", "--owner-email", "owner@example.test"])).toThrow("ouro connect")
    expect(() => parseOuroCommand(["account", "ensure", "--agent", "Slugger", "--owner-email", "owner@example.test"])).toThrow("ouro account ensure")
    expect(() => parseOuroCommand(["mail"])).toThrow("ouro mail backfill-indexes")
    expect(() => parseOuroCommand(["mail", "status"])).toThrow("ouro mail backfill-indexes")
    expect(() => parseOuroCommand(["mail", "import-mbox", "--file", "/tmp/hey.mbox"])).toThrow("ouro mail backfill-indexes")
    expect(() => parseOuroCommand(["mail", "backfill-indexes", "extra"])).toThrow("ouro mail backfill-indexes")
    expect(() => parseOuroCommand(["mail", "sync-cache", "--foreground"])).toThrow("ouro mail sync-cache")
    expect(() => parseOuroCommand(["mail", "sync-cache", "leftover"])).toThrow("ouro mail sync-cache")
    for (const malformedArgs of [
      ["--agent"],
      ["--agent", ""],
      ["--agent", "   "],
      ["--agent", "--agent"],
      ["--agent", "--json"],
      ["--agent", "  --json"],
      ["--agent", "Slugger", "--agent", "Juniper"],
      ["--agent", "Slugger", "--json"],
    ]) {
      expect(() => parseOuroCommand(["mail", "sync-cache", ...malformedArgs])).toThrow("ouro mail sync-cache")
    }
    expect(() => parseOuroCommand(["account"])).toThrow("ouro account ensure")
    expect(() => parseOuroCommand(["account", "reset"])).toThrow("ouro account ensure")
    expect(() => parseOuroCommand(["account", "ensure", "extra"])).toThrow("ouro account ensure")
  })

  it("rejects malformed provider command shapes with direct usage", () => {
    emitTestEvent("provider cli parse malformed")

    expect(() => parseOuroCommand(["use", "--agent", "Slugger", "--lane", "sideways", "--provider", "minimax", "--model", "m"]))
      .toThrow("lane")
    expect(() => parseOuroCommand(["use", "--agent", "Slugger", "--lane", "inner", "--provider", "not-real", "--model", "m"]))
      .toThrow("ouro use [--agent <name>]")
    expect(() => parseOuroCommand(["use", "--agent", "Slugger", "--lane", "inner", "--provider", "minimax"]))
      .toThrow("ouro use [--agent <name>]")
    expect(() => parseOuroCommand(["use", "--agent", "Slugger", "--provider", "minimax", "--model", "m"]))
      .toThrow("ouro use [--agent <name>]")
    expect(() => parseOuroCommand(["use", "--agent", "Slugger", "--lane", "inner", "--provider", "minimax", "--model", "m", "--surprise"]))
      .toThrow("ouro use [--agent <name>]")
    expect(() => parseOuroCommand(["check", "--agent", "Slugger"]))
      .toThrow("ouro check [--agent <name>]")
    expect(() => parseOuroCommand(["status", "--agent", "Slugger", "extra"]))
      .toThrow("ouro status [--agent <name>] [--json]")
  })
})

describe("provider CLI command execution", () => {
  it("resolves a missing cache-sync agent and fails closed when fresh runtime credentials are unavailable", async () => {
    emitTestEvent("provider cli mail sync cache fresh credentials")
    const bundlesRoot = makeTempDir("provider-cli-mail-sync-cache-bundles")
    const homeDir = makeTempDir("provider-cli-mail-sync-cache-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    runtimeCredentials.cacheRuntimeCredentialConfig("Slugger", {
      mailroom: { azureAccountUrl: "https://stale.example.invalid" },
    })
    const cacheRoot = path.join(agentRoot(bundlesRoot, "Slugger"), "state", "mail-search")
    fs.mkdirSync(cacheRoot, { recursive: true })
    const sentinel = path.join(cacheRoot, "preserve.json")
    fs.writeFileSync(sentinel, "preserve stale cache")

    await expect(runOuroCli(["mail", "sync-cache"], makeCliDeps(homeDir, bundlesRoot, {
      listDiscoveredAgents: () => ["Slugger"],
    })))
      .rejects.toThrow(/Slugger.*runtime\/config|runtime\/config.*Slugger/i)
    expect(fs.readFileSync(sentinel, "utf-8")).toBe("preserve stale cache")
  })

  it("prints Voice setup guidance without collecting secrets in-process", async () => {
    emitTestEvent("provider cli connect voice")
    const bundlesRoot = makeTempDir("provider-cli-connect-voice-bundles")
    const homeDir = makeTempDir("provider-cli-connect-voice-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const result = await runOuroCli(["connect", "voice", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("Voice foundation for Slugger")
    expect(result).toContain("voice.openaiSipProjectId")
    expect(result).toContain("voice.openaiSipWebhookSecret")
    expect(result).toContain("/voice/agents/slugger/sip/openai")
    expect(result).toContain("integrations.elevenLabsApiKey")
    expect(result).toContain("integrations.elevenLabsVoiceId")
    expect(result).toContain("voice.whisperCliPath")
    expect(result).toContain("voice.whisperModelPath")
    expect(result).toContain("voice.twilioPublicUrl")
    expect(result).toContain("voice.twilioTransportMode")
    expect(result).toContain("voice.twilioPlaybackMode")
    expect(result).toContain("/voice/agents/slugger/twilio")
    expect(result).toContain("Phone testing should use SIP when the carrier can route it")
  })

  it("uses a safe fallback segment in Voice setup guidance for punctuation-only agent names", async () => {
    emitTestEvent("provider cli connect voice fallback path")
    const bundlesRoot = makeTempDir("provider-cli-connect-voice-fallback-bundles")
    const homeDir = makeTempDir("provider-cli-connect-voice-fallback-home")
    writeAgentConfig(bundlesRoot, "!!!")

    const result = await runOuroCli(["connect", "voice", "--agent", "!!!"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("Voice foundation for !!!")
    expect(result).toContain("/voice/agents/agent/twilio")
  })

  it("verifies Ouro Workbench runtime injection without writing synced bundle config", async () => {
    emitTestEvent("provider cli connect workbench")
    const bundlesRoot = makeTempDir("provider-cli-connect-workbench-bundles")
    const homeDir = makeTempDir("provider-cli-connect-workbench-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.sync = { enabled: true }
    })
    initBundleGit(agentRoot(bundlesRoot, "Slugger"))
    const mcpPath = path.join(homeDir, "Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP")
    fs.mkdirSync(path.dirname(mcpPath), { recursive: true })
    fs.writeFileSync(mcpPath, "#!/bin/sh\n", "utf-8")

    const result = await runOuroCli(["connect", "workbench", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    const config = JSON.parse(fs.readFileSync(path.join(agentRoot(bundlesRoot, "Slugger"), "agent.json"), "utf-8")) as {
      senses?: { workbench?: { enabled?: boolean } }
      mcpServers?: { ouro_workbench?: { command?: string; args?: string[] } }
    }

    expect(result).toContain("Workbench runtime injection ready for Slugger")
    expect(result).toContain(`OuroWorkbenchMCP found: ${mcpPath}`)
    expect(result).toContain(`boss launch path: ouro acp-serve --agent Slugger --workbench-mcp ${mcpPath}`)
    expect(result).toContain("provider secrets stay in the agent vault")
    expect(result).not.toContain("bundle sync:")
    expect(config.senses?.workbench).toBeUndefined()
    expect(config.mcpServers?.ouro_workbench).toBeUndefined()
  })

  it("does not create Workbench placeholder config when connecting unrelated senses", async () => {
    emitTestEvent("provider cli connect a2a no workbench placeholder")
    const bundlesRoot = makeTempDir("provider-cli-connect-a2a-no-workbench-bundles")
    const homeDir = makeTempDir("provider-cli-connect-a2a-no-workbench-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const result = await runOuroCli(["connect", "a2a", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    const config = JSON.parse(fs.readFileSync(path.join(agentRoot(bundlesRoot, "Slugger"), "agent.json"), "utf-8")) as {
      senses?: Record<string, unknown>
    }

    expect(result).toContain("A2A connected for Slugger")
    expect(config.senses?.a2a).toEqual({ enabled: true })
    expect(config.senses?.workbench).toBeUndefined()
  })

  it("connects Workbench from the system install fallback without depending on malformed MCP config", async () => {
    emitTestEvent("provider cli connect workbench system fallback")
    const bundlesRoot = makeTempDir("provider-cli-connect-workbench-system-bundles")
    const homeDir = makeTempDir("provider-cli-connect-workbench-system-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.mcpServers = [] as unknown as NonNullable<typeof config.mcpServers>
    })
    const expectedMcpPath = path.join(os.homedir(), "Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP")

    const result = await runOuroCli(["connect", "workbench", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      homeDir: undefined,
      existsSync: (filePath) => filePath === expectedMcpPath,
    }))
    const config = JSON.parse(fs.readFileSync(path.join(agentRoot(bundlesRoot, "Slugger"), "agent.json"), "utf-8")) as {
      senses?: { workbench?: { enabled?: boolean } }
      mcpServers?: unknown
    }

    expect(result).toContain("Workbench runtime injection ready for Slugger")
    expect(result).toContain(`OuroWorkbenchMCP found: ${expectedMcpPath}`)
    expect(config.senses?.workbench).toBeUndefined()
    expect(config.mcpServers).toEqual([])
  })

  it("removes stale Workbench bundle entries while preserving existing MCP registrations", async () => {
    emitTestEvent("provider cli connect workbench preserves mcp")
    const bundlesRoot = makeTempDir("provider-cli-connect-workbench-preserve-bundles")
    const homeDir = makeTempDir("provider-cli-connect-workbench-preserve-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        workbench: { enabled: true },
      }
      config.mcpServers = {
        existing_server: { command: "/usr/bin/true", args: ["--ok"] },
        ouro_workbench: { command: "/stale/OuroWorkbenchMCP", args: [] },
      }
    })
    const mcpPath = path.join(homeDir, "Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP")
    fs.mkdirSync(path.dirname(mcpPath), { recursive: true })
    fs.writeFileSync(mcpPath, "#!/bin/sh\n", "utf-8")

    await runOuroCli(["connect", "workbench", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    const config = JSON.parse(fs.readFileSync(path.join(agentRoot(bundlesRoot, "Slugger"), "agent.json"), "utf-8")) as {
      senses?: Record<string, unknown>
      mcpServers?: Record<string, unknown>
    }

    expect(config.mcpServers?.existing_server).toEqual({ command: "/usr/bin/true", args: ["--ok"] })
    expect(config.mcpServers?.ouro_workbench).toBeUndefined()
    expect(config.senses?.workbench).toBeUndefined()
  })

  it("removes disabled or malformed Workbench leftovers as stale bundle entries", async () => {
    emitTestEvent("provider cli connect workbench stale disabled malformed")
    const bundlesRoot = makeTempDir("provider-cli-connect-workbench-disabled-stale-bundles")
    const homeDir = makeTempDir("provider-cli-connect-workbench-disabled-stale-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        workbench: { enabled: false },
      }
      config.mcpServers = {
        existing_server: { command: "/usr/bin/true", args: ["--ok"] },
        ouro_workbench: { command: 42, args: [] },
      }
      config.sync = { enabled: true, remote: "origin" }
    })
    const mcpPath = path.join(homeDir, "Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP")
    fs.mkdirSync(path.dirname(mcpPath), { recursive: true })
    fs.writeFileSync(mcpPath, "#!/bin/sh\n", "utf-8")

    const result = await runOuroCli(["connect", "workbench", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    const config = JSON.parse(fs.readFileSync(path.join(agentRoot(bundlesRoot, "Slugger"), "agent.json"), "utf-8")) as {
      senses?: Record<string, unknown>
      mcpServers?: Record<string, unknown>
    }

    expect(result).toContain("agent.json: removed stale senses.workbench / mcpServers.ouro_workbench entries")
    expect(result).toContain("bundle sync: could not push bundle changes")
    expect(config.mcpServers?.existing_server).toEqual({ command: "/usr/bin/true", args: ["--ok"] })
    expect(config.mcpServers?.ouro_workbench).toBeUndefined()
    expect(config.senses?.workbench).toBeUndefined()
  })

  it("explains the missing app install path before connecting Workbench", async () => {
    emitTestEvent("provider cli connect workbench missing app")
    const bundlesRoot = makeTempDir("provider-cli-connect-workbench-missing-bundles")
    const homeDir = makeTempDir("provider-cli-connect-workbench-missing-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli(["connect", "workbench", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      existsSync: () => false,
    })))
      .rejects.toThrow("Ouro Workbench is not installed for Slugger")
  })

  it("cleans stale Workbench bundle entries even when the app is missing", async () => {
    emitTestEvent("provider cli connect workbench missing app cleans stale")
    const bundlesRoot = makeTempDir("provider-cli-connect-workbench-missing-cleans-bundles")
    const homeDir = makeTempDir("provider-cli-connect-workbench-missing-cleans-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        workbench: { enabled: false },
      }
      config.mcpServers = {
        existing_server: { command: "/usr/bin/true", args: ["--ok"] },
        ouro_workbench: { command: "/missing/OuroWorkbenchMCP", args: [] },
      }
      config.sync = { enabled: true, remote: "origin" }
    })

    await expect(runOuroCli(["connect", "workbench", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      existsSync: () => false,
    })))
      .rejects.toThrow(/agent\.json: removed stale senses\.workbench \/ mcpServers\.ouro_workbench entries[\s\S]*bundle sync: could not push bundle changes/)
    const config = JSON.parse(fs.readFileSync(path.join(agentRoot(bundlesRoot, "Slugger"), "agent.json"), "utf-8")) as {
      senses?: Record<string, unknown>
      mcpServers?: Record<string, unknown>
    }

    expect(config.mcpServers?.existing_server).toEqual({ command: "/usr/bin/true", args: ["--ok"] })
    expect(config.mcpServers?.ouro_workbench).toBeUndefined()
    expect(config.senses?.workbench).toBeUndefined()
  })

  it("surfaces stale Workbench MCP registration in the root connect bay", async () => {
    emitTestEvent("provider cli connect menu workbench stale mcp")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-workbench-stale-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-workbench-stale-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const missingMcpPath = path.join(homeDir, "Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        workbench: { enabled: true },
      }
      config.mcpServers = {
        ouro_workbench: { command: missingMcpPath, args: [] },
      }
    })
    const prompts: string[] = []

    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      existsSync: () => false,
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    const prompt = joinedPrompt(prompts)
    expect(result).toBe("connect cancelled.")
    expectConnectStatus(prompt, 9, "Ouro Workbench", "missing")
    expect(prompt).toContain("stale bundle entry detected: remove senses.workbench")
    expect(prompt).toContain("mcpServers.ouro_workbench; Workbench tools are injected at runtime instead")
    expect(prompt).toContain("OuroWorkbenchMCP not found in ~/Applications or /Applications")
  })

  it("surfaces installed stale Workbench bundle config as needs attention in the root connect bay", async () => {
    emitTestEvent("provider cli connect menu workbench installed stale")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-workbench-installed-stale-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-workbench-installed-stale-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const mcpPath = path.join(homeDir, "Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP")
    fs.mkdirSync(path.dirname(mcpPath), { recursive: true })
    fs.writeFileSync(mcpPath, "#!/bin/sh\n", "utf-8")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        workbench: { enabled: true },
      }
    })
    const prompts: string[] = []

    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    const prompt = joinedPrompt(prompts)
    expect(result).toBe("connect cancelled.")
    expectConnectStatus(prompt, 9, "Ouro Workbench", "needs attention")
    expect(prompt).toContain("OuroWorkbenchMCP found:")
    expect(prompt).toContain("Workbench.app/Contents/MacOS/OuroWorkbenchMCP")
    expect(prompt).toContain("stale bundle entry detected: remove senses.workbench")
  })

  it("shows installed Workbench as ready when agent.json only has a disabled Workbench sense", async () => {
    emitTestEvent("provider cli connect menu workbench installed disabled sense")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-workbench-installed-disabled-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-workbench-installed-disabled-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const mcpPath = path.join(homeDir, "Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP")
    fs.mkdirSync(path.dirname(mcpPath), { recursive: true })
    fs.writeFileSync(mcpPath, "#!/bin/sh\n", "utf-8")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        workbench: { enabled: false },
      }
    })
    const prompts: string[] = []

    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    const prompt = joinedPrompt(prompts)
    expect(result).toBe("connect cancelled.")
    expectConnectStatus(prompt, 9, "Ouro Workbench", "ready")
    expect(prompt).not.toContain("stale bundle entry detected")
  })

  it("shows installed Workbench runtime injection as ready without a bundle sense", async () => {
    emitTestEvent("provider cli connect menu workbench installed not attached")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-workbench-installed-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-workbench-installed-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const mcpPath = path.join(homeDir, "Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP")
    fs.mkdirSync(path.dirname(mcpPath), { recursive: true })
    fs.writeFileSync(mcpPath, "#!/bin/sh\n", "utf-8")
    const prompts: string[] = []

    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    const prompt = joinedPrompt(prompts)
    expect(result).toBe("connect cancelled.")
    expectConnectStatus(prompt, 9, "Ouro Workbench", "ready")
    expect(prompt).toContain("bundle state: clean; no senses.workbench or mcpServers.ouro_workbench entry")
    expect(prompt).toContain("required")
    expect(prompt).toContain("OuroWorkbenchMCP found:")
  })

  it("shows Workbench as missing when the app is not installed or registered", async () => {
    emitTestEvent("provider cli connect menu workbench missing")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-workbench-missing-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-workbench-missing-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const prompts: string[] = []

    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      existsSync: () => false,
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    const prompt = joinedPrompt(prompts)
    expect(result).toBe("connect cancelled.")
    expectConnectStatus(prompt, 9, "Ouro Workbench", "missing")
    expect(prompt).toContain("bundle state: clean; no senses.workbench or mcpServers.ouro_workbench entry")
    expect(prompt).toContain("required")
    expect(prompt).toContain("OuroWorkbenchMCP not found in ~/Applications or /Applications")
  })

  it("routes Workbench setup from the root connect bay", async () => {
    emitTestEvent("provider cli connect menu workbench")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-workbench-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-workbench-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const mcpPath = path.join(homeDir, "Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP")
    fs.mkdirSync(path.dirname(mcpPath), { recursive: true })
    fs.writeFileSync(mcpPath, "#!/bin/sh\n", "utf-8")
    const prompts: string[] = []

    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "9"
      },
    }))

    expect(joinedPrompt(prompts)).toContain("9. Ouro Workbench")
    expect(result).toContain("Workbench runtime injection ready for Slugger")
  })

  it("routes Voice setup from the root connect bay", async () => {
    emitTestEvent("provider cli connect menu voice")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-voice-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-voice-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const prompts: string[] = []

    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "voice"
      },
    }))

    expect(joinedPrompt(prompts)).toContain("7. Voice")
    expect(result).toContain("Voice foundation for Slugger")
  })

  it("shows Voice as not attached when the local Whisper.cpp model path is missing", async () => {
    emitTestEvent("provider cli connect menu voice incomplete")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-voice-incomplete-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-voice-incomplete-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        voice: { enabled: true },
      }
    })
    writeProviderCredentialPool(homeDir, credentialPool())
    writeRuntimeConfig("Slugger", {
      integrations: {
        elevenLabsApiKey: "eleven-secret",
        elevenLabsVoiceId: "voice_123",
      },
    })
    writeMachineIdentity(homeDir, "machine_voice_incomplete")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/machines/machine_voice_incomplete/config", runtimeConfigSecret({
      voice: {
        whisperCliPath: "/opt/homebrew/bin/whisper-cli",
      },
    }))

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    const prompt = joinedPrompt(prompts)
    expect(result).toBe("connect cancelled.")
    expectConnectStatus(prompt, 7, "Voice", "not attached")
    expect(prompt).toContain("missing voice.whisperModelPath")
  })

  it("shows Voice as not attached when the ElevenLabs key and Whisper.cpp CLI path are missing", async () => {
    emitTestEvent("provider cli connect menu voice missing key and cli")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-voice-missing-key-cli-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-voice-missing-key-cli-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        voice: { enabled: true },
      }
    })
    writeProviderCredentialPool(homeDir, credentialPool())
    writeRuntimeConfig("Slugger", {
      integrations: {},
    })
    writeMachineIdentity(homeDir, "machine_voice_missing_key_cli")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/machines/machine_voice_missing_key_cli/config", runtimeConfigSecret({
      voice: {
        whisperModelPath: "/models/ggml-base.en.bin",
      },
    }))

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    const prompt = joinedPrompt(prompts)
    expect(result).toBe("connect cancelled.")
    expectConnectStatus(prompt, 7, "Voice", "not attached")
    expect(prompt).toContain("missing integrations.elevenLabsApiKey")
    expect(prompt).toContain("missing integrations.elevenLabsVoiceId")
    expect(prompt).toContain("missing voice.whisperCliPath")
  })

  it("connects Mail as a vault-coupled portable agent sense", async () => {
    emitTestEvent("provider cli connect mail")
    const bundlesRoot = makeTempDir("provider-cli-connect-mail-bundles")
    const homeDir = makeTempDir("provider-cli-connect-mail-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const promptInput = vi.fn(async () => "")

    const result = await runOuroCli(["connect", "mail", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput,
    }))

    expect(result).toContain("Agent Mail connected for Slugger")
    expect(result).toContain("mailbox: slugger@ouro.bot")
    expect(result).not.toContain("delegated alias:")
    expect(promptInput).not.toHaveBeenCalled()
    expect(result).toContain("private mail keys were not printed")
    expect(result).not.toContain("PRIVATE KEY")
    const stored = readRuntimeSecret("Slugger")
    expect(stored.config.mailroom).toEqual(expect.objectContaining({
      mailboxAddress: "slugger@ouro.bot",
      registryPath: path.join(agentRoot(bundlesRoot, "Slugger"), "state", "mailroom", "registry.json"),
      storePath: path.join(agentRoot(bundlesRoot, "Slugger"), "state", "mailroom"),
    }))
    const privateKeys = (stored.config.mailroom as Record<string, unknown>).privateKeys as Record<string, string>
    expect(Object.keys(privateKeys)).toEqual([expect.stringMatching(/^mail_slugger-native_/)])
    expect(Object.values(privateKeys).every((value) => value.includes("BEGIN PRIVATE KEY"))).toBe(true)
    const registryPath = (stored.config.mailroom as Record<string, unknown>).registryPath as string
    const registry = JSON.parse(fs.readFileSync(registryPath, "utf-8")) as { mailboxes: Array<Record<string, unknown>>; sourceGrants?: unknown }
    expect(registry.mailboxes[0]).toMatchObject({
      agentId: "slugger",
      canonicalAddress: "slugger@ouro.bot",
    })
    expect(registry.sourceGrants ?? []).toEqual([])
    expect(readAgentConfig(bundlesRoot, "Slugger").senses).toMatchObject({
      mail: { enabled: true },
    })
  })

  it("reports bundle sync when connecting Mail and preserves SerpentGuide as vaultless", async () => {
    emitTestEvent("provider cli connect mail bundle sync")
    const bundlesRoot = makeTempDir("provider-cli-connect-mail-no-source-bundles")
    const homeDir = makeTempDir("provider-cli-connect-mail-no-source-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.sync = { enabled: true, remote: "origin" }
    })

    const result = await runOuroCli(["connect", "mail", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async () => "",
    }))

    expect(result).toContain("mailbox: slugger@ouro.bot")
    expect(result).toContain("bundle sync: could not push bundle changes")
    await expect(runOuroCli(["connect", "mail", "--agent", "SerpentGuide"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => "",
    }))).rejects.toThrow("SerpentGuide has no persistent runtime credentials")
  })

  it("routes Mail setup from the root connect bay", async () => {
    emitTestEvent("provider cli connect menu mail")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-mail-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-mail-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const answers = ["mail", ""]

    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async () => answers.shift() ?? "",
    }))

    expect(result).toContain("Agent Mail connected for Slugger")
    expect(result).toContain("mailbox: slugger@ouro.bot")
  })

  it("preserves existing runtime config when connecting Mail", async () => {
    emitTestEvent("provider cli connect mail preserves runtime")
    const bundlesRoot = makeTempDir("provider-cli-connect-mail-preserve-runtime-bundles")
    const homeDir = makeTempDir("provider-cli-connect-mail-preserve-runtime-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeRuntimeConfig("Slugger", {
      integrations: {
        perplexityApiKey: "pplx-secret",
      },
    })
    const result = await runOuroCli(["connect", "mail", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
    }))

    expect(result).toContain("mailbox: slugger@ouro.bot")
    const stored = readRuntimeSecret("Slugger")
    expect(stored.config.integrations).toEqual({ perplexityApiKey: "pplx-secret" })
  })

  it("keeps Mail setup idempotent across reruns", async () => {
    emitTestEvent("provider cli connect mail idempotent")
    const bundlesRoot = makeTempDir("provider-cli-connect-mail-idempotent-bundles")
    const homeDir = makeTempDir("provider-cli-connect-mail-idempotent-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await runOuroCli(["connect", "mail", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
    }))
    const firstStored = readRuntimeSecret("Slugger")
    const firstMailroom = firstStored.config.mailroom as Record<string, unknown>
    const firstPrivateKeys = firstMailroom.privateKeys as Record<string, string>
    const firstRegistryPath = firstMailroom.registryPath as string
    const firstRegistry = JSON.parse(fs.readFileSync(firstRegistryPath, "utf-8")) as { mailboxes: Array<Record<string, unknown>> }

    const second = await runOuroCli(["connect", "mail", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
    }))
    expect(second).toContain("Agent Mail connected for Slugger")
    expect(second).toContain("mailbox: slugger@ouro.bot")
    const secondStored = readRuntimeSecret("Slugger")
    const secondMailroom = secondStored.config.mailroom as Record<string, unknown>
    expect(secondMailroom.registryPath).toBe(firstRegistryPath)
    expect(secondMailroom.privateKeys).toEqual(firstPrivateKeys)
    const secondRegistry = JSON.parse(fs.readFileSync(firstRegistryPath, "utf-8")) as { mailboxes: Array<Record<string, unknown>> }
    expect(secondRegistry.mailboxes).toEqual(firstRegistry.mailboxes)
  })

  it("uses hosted Mail Control for production account setup and stores returned Blob coordinates", async () => {
    emitTestEvent("provider cli hosted mail control account ensure")
    const bundlesRoot = makeTempDir("provider-cli-hosted-account-ensure-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-account-ensure-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger")
    fetchMock.mockImplementationOnce(async (input: RequestInfo | URL, init?: RequestInit) => {
      expectHostedEnsureRequest(input, init, {
        agentId: "Slugger",
      })
      return mockJsonResponse(hostedEnsureResponse())
    })

    const result = await runOuroCli([
      "account",
      "ensure",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))

    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(result).toContain("Ouro work substrate ready for Slugger")
    expect(result).toContain(`Hosted Mail Control: ${HOSTED_MAIL_CONTROL_URL}`)
    expect(result).toContain(`Blob store: ${HOSTED_BLOB_ACCOUNT_URL}/mailroom`)
    expect(result).toContain("private mail keys were not printed")
    expect(result).not.toContain(HOSTED_NATIVE_KEY)
    const stored = readRuntimeSecret("Slugger")
    expect(stored.config.workSubstrate).toEqual(expect.objectContaining({
      mode: "hosted",
    }))
    expect(stored.config.mailroom).toEqual(expect.objectContaining({
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      registryAzureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      registryContainer: "mailroom",
      registryBlob: "registry/mailroom.json",
      registryDomain: "ouro.bot",
      registryRevision: "1:1:777",
      privateKeys: {
        mail_slugger_native: HOSTED_NATIVE_KEY,
      },
    }))
    expect(fs.existsSync(path.join(agentRoot(bundlesRoot, "Slugger"), "state", "mailroom", "registry.json"))).toBe(false)
    expect(readAgentConfig(bundlesRoot, "Slugger").senses).toMatchObject({
      mail: { enabled: true },
    })
  })

  it("preserves vault-held hosted mail keys when Mail Control returns no new secrets", async () => {
    emitTestEvent("provider cli hosted mail control preserves keys")
    const bundlesRoot = makeTempDir("provider-cli-hosted-preserve-keys-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-preserve-keys-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const privateKeys = {
      mail_slugger_native: HOSTED_NATIVE_KEY,
    }
    writeHostedWorkSubstrateConfig("Slugger", {
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      registryRevision: "1:1:700",
      privateKeys,
    })
    fetchMock.mockImplementationOnce(async (input: RequestInfo | URL, init?: RequestInit) => {
      expectHostedEnsureRequest(input, init, {
        agentId: "Slugger",
      })
      return mockJsonResponse(hostedEnsureResponse({
        addedMailbox: false,
        generatedPrivateKeys: {},
        publicRegistry: {
          kind: "azure-blob",
          azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
          container: "mailroom",
          blob: "registry/mailroom.json",
          domain: "ouro.bot",
          revision: "1:1:778",
        },
      }))
    })

    await runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))

    const mailroom = readRuntimeSecret("Slugger").config.mailroom as Record<string, unknown>
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(mailroom.privateKeys).toEqual(privateKeys)
    expect(mailroom.registryRevision).toBe("1:1:778")
  })

  it("ignores stale local registry paths during hosted Mail repair", async () => {
    emitTestEvent("provider cli hosted mail control ignores stale local registry")
    const bundlesRoot = makeTempDir("provider-cli-hosted-stale-local-registry-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-stale-local-registry-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const mailStateDir = path.join(agentRoot(bundlesRoot, "Slugger"), "state", "mailroom")
    fs.mkdirSync(mailStateDir, { recursive: true })
    const registryPath = path.join(mailStateDir, "registry.json")
    fs.writeFileSync(registryPath, "{not-json", "utf-8")
    writeHostedWorkSubstrateConfig("Slugger", {
      mailboxAddress: "stale-local@ouro.bot",
      registryPath,
      storePath: mailStateDir,
      privateKeys: {
        mail_slugger_old: "old-key",
      },
    })
    fetchMock.mockImplementationOnce(async (input: RequestInfo | URL, init?: RequestInit) => {
      expectHostedEnsureRequest(input, init, {
        agentId: "Slugger",
      })
      return mockJsonResponse(hostedEnsureResponse())
    })

    await runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))

    const mailroom = readRuntimeSecret("Slugger").config.mailroom as Record<string, unknown>
    expect(mailroom.mailboxAddress).toBe("slugger@ouro.bot")
    expect(mailroom.registryPath).toBeUndefined()
    expect(mailroom.storePath).toBeUndefined()
    expect(mailroom.privateKeys).toEqual({
      mail_slugger_old: "old-key",
      mail_slugger_native: HOSTED_NATIVE_KEY,
    })
  })

  // ── Assertion widening ──────────────────────────────────────────────────
  //
  // requiredHostedKeyIds derives the asserted set from the ensure response's
  // mailbox record alone, so anything the response omits is never asserted.
  // The registry is consulted too, for this agent's own mailboxes: a key the
  // registry declares but the vault never received must fail setup.
  //
  // Registry agentId is lowercase "slugger" while the CLI agent is "Slugger" —
  // the same divergence this repo's own hosted ensure fixture carries — so
  // these also pin the case-insensitive match.
  function hostedRegistryFixture(mailboxes: Array<{ keyId: string; agentId?: string }>): MailroomRegistry {
    return {
      schemaVersion: 1,
      domain: "ouro.bot",
      mailboxes: mailboxes.map((mailbox, index) => ({
        agentId: mailbox.agentId ?? "slugger",
        mailboxId: `mailbox_${index}`,
        canonicalAddress: `${mailbox.agentId ?? "slugger"}@ouro.bot`,
        keyId: mailbox.keyId,
        publicKeyPem: "-----BEGIN PUBLIC KEY-----\n",
        defaultPlacement: "screener",
      })),
    }
  }

  function hostedEnsureWithoutNewKeys(): Record<string, unknown> {
    return hostedEnsureResponse({
      addedMailbox: false,
      generatedPrivateKeys: {},
    })
  }

  async function runHostedConnectMail(
    homeDir: string,
    bundlesRoot: string,
    readRegistry: () => Promise<MailroomRegistry>,
  ): Promise<string> {
    return runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
      readMailroomRegistry: readRegistry,
    }))
  }

  it("detects a registry-declared key the ensure response omitted and the vault never received", async () => {
    emitTestEvent("provider cli hosted mail control asserts registry keys")
    const bundlesRoot = makeTempDir("provider-cli-hosted-registry-assert-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-registry-assert-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger", {
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      privateKeys: { mail_slugger_native: HOSTED_NATIVE_KEY },
    })
    fetchMock.mockImplementationOnce(async () => mockJsonResponse(hostedEnsureWithoutNewKeys()))

    await expect(runHostedConnectMail(homeDir, bundlesRoot, async () => hostedRegistryFixture([
      { keyId: "mail_slugger_native" },
      { keyId: "mail_slugger-native_6e7b4bfa34c0b826" },
    ]))).rejects.toThrow("mail_slugger-native_6e7b4bfa34c0b826")
  })

  it("completes hosted setup when the registry declares only keys the vault already holds", async () => {
    emitTestEvent("provider cli hosted mail control registry keys covered")
    const bundlesRoot = makeTempDir("provider-cli-hosted-registry-covered-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-registry-covered-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger", {
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      privateKeys: {
        mail_slugger_native: HOSTED_NATIVE_KEY,
      },
    })
    fetchMock.mockImplementationOnce(async () => mockJsonResponse(hostedEnsureWithoutNewKeys()))

    await runHostedConnectMail(homeDir, bundlesRoot, async () => ({
      ...hostedRegistryFixture([{ keyId: "mail_slugger_native" }]),
      // A retired delegated source grant left in the registry is not this agent's key to hold.
      sourceGrants: [{ agentId: "slugger", keyId: "mail_slugger_hey", enabled: true }],
    }) as MailroomRegistry)

    const mailroom = readRuntimeSecret("Slugger").config.mailroom as Record<string, unknown>
    expect(mailroom.privateKeys).toEqual({
      mail_slugger_native: HOSTED_NATIVE_KEY,
    })
  })

  it("does not assert other agents' registry keys against this agent's vault", async () => {
    emitTestEvent("provider cli hosted mail control ignores other agents registry keys")
    const bundlesRoot = makeTempDir("provider-cli-hosted-registry-other-agent-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-registry-other-agent-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger", {
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      privateKeys: { mail_slugger_native: HOSTED_NATIVE_KEY },
    })
    fetchMock.mockImplementationOnce(async () => mockJsonResponse(hostedEnsureWithoutNewKeys()))

    await runHostedConnectMail(homeDir, bundlesRoot, async () => hostedRegistryFixture([
      { keyId: "mail_slugger_native" },
      { keyId: "mail_codex-native_deadbeef", agentId: "codex" },
    ]))

    const mailroom = readRuntimeSecret("Slugger").config.mailroom as Record<string, unknown>
    expect(mailroom.privateKeys).toEqual({ mail_slugger_native: HOSTED_NATIVE_KEY })
  })

  // Degrading to the response-only assertion keeps this additive: an
  // unreachable registry must not refuse a setup that previously succeeded.
  it("falls back to the ensure response's key ids when the registry cannot be read", async () => {
    emitTestEvent("provider cli hosted mail control registry unreadable")
    const bundlesRoot = makeTempDir("provider-cli-hosted-registry-unreadable-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-registry-unreadable-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger", {
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      privateKeys: { mail_slugger_native: HOSTED_NATIVE_KEY },
    })
    fetchMock.mockImplementationOnce(async () => mockJsonResponse(hostedEnsureWithoutNewKeys()))

    await runHostedConnectMail(homeDir, bundlesRoot, async () => {
      throw new Error("registry blob unreachable")
    })

    const mailroom = readRuntimeSecret("Slugger").config.mailroom as Record<string, unknown>
    expect(mailroom.privateKeys).toEqual({ mail_slugger_native: HOSTED_NATIVE_KEY })
  })

  it("passes the configured managed identity through to the registry read", async () => {
    emitTestEvent("provider cli hosted mail control registry managed identity")
    const bundlesRoot = makeTempDir("provider-cli-hosted-registry-mi-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-registry-mi-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger", {
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      azureManagedIdentityClientId: "11111111-2222-3333-4444-555555555555",
      privateKeys: { mail_slugger_native: HOSTED_NATIVE_KEY },
    })
    fetchMock.mockImplementationOnce(async () => mockJsonResponse(hostedEnsureWithoutNewKeys()))
    const seen: Array<Record<string, unknown>> = []

    await runHostedConnectMail(homeDir, bundlesRoot, async (config) => {
      seen.push(config as unknown as Record<string, unknown>)
      return hostedRegistryFixture([{ keyId: "mail_slugger_native" }])
    })

    expect(seen[0]).toEqual(expect.objectContaining({
      azureManagedIdentityClientId: "11111111-2222-3333-4444-555555555555",
      registryAzureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      registryContainer: "mailroom",
      registryBlob: "registry/mailroom.json",
    }))
  })

  // Without an injected reader the CLI must fall through to the real
  // readMailroomRegistry. Spied here rather than left live so the assertion
  // proves the wiring without reaching Azure.
  it("uses the production registry reader when no reader is injected", async () => {
    emitTestEvent("provider cli hosted mail control default registry reader")
    const bundlesRoot = makeTempDir("provider-cli-hosted-registry-default-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-registry-default-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger", {
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      privateKeys: { mail_slugger_native: HOSTED_NATIVE_KEY },
    })
    fetchMock.mockImplementationOnce(async () => mockJsonResponse(hostedEnsureWithoutNewKeys()))
    const registrySpy = vi.spyOn(mailroomReader, "readMailroomRegistry").mockRejectedValue("bare string rejection")

    try {
      await runOuroCli([
        "connect",
        "mail",
        "--agent",
        "Slugger",
      ], makeCliDeps(homeDir, bundlesRoot, {
        now: () => Date.parse(NOW),
        detectMode: () => "production",
        readMailroomRegistry: undefined,
      }))

      expect(registrySpy).toHaveBeenCalledTimes(1)
      const mailroom = readRuntimeSecret("Slugger").config.mailroom as Record<string, unknown>
      expect(mailroom.privateKeys).toEqual({ mail_slugger_native: HOSTED_NATIVE_KEY })
    } finally {
      registrySpy.mockRestore()
    }
  })

  it("reports hosted registry and vault drift when Mail Control no longer has a missing one-time key", async () => {
    emitTestEvent("provider cli hosted mail control drift")
    const bundlesRoot = makeTempDir("provider-cli-hosted-drift-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-drift-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger", {
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      privateKeys: {},
    })
    fetchMock.mockImplementationOnce(async (input: RequestInfo | URL, init?: RequestInit) => {
      expectHostedEnsureRequest(input, init, {
        agentId: "Slugger",
      })
      return mockJsonResponse(hostedEnsureResponse({
        addedMailbox: false,
        generatedPrivateKeys: {},
      }))
    })

    await expect(runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))).rejects.toThrow("--rotate-missing-mail-keys")
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  it("rotates missing hosted mail keys only when explicitly requested", async () => {
    emitTestEvent("provider cli hosted mail control rotates missing keys")
    const bundlesRoot = makeTempDir("provider-cli-hosted-rotate-missing-keys-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-rotate-missing-keys-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger", {
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      privateKeys: {},
    })
    fetchMock
      .mockImplementationOnce(async (input: RequestInfo | URL, init?: RequestInit) => {
        expectHostedEnsureRequest(input, init, {
          agentId: "Slugger",
        })
        return mockJsonResponse(hostedEnsureResponse({
          addedMailbox: false,
            generatedPrivateKeys: {},
        }))
      })
      .mockImplementationOnce(async (input: RequestInfo | URL, init?: RequestInit) => {
        expectHostedRotateRequest(input, init, {
          agentId: "Slugger",
          rotateMailbox: true,
          reason: "missing private mail keys in agent vault",
        })
        return mockJsonResponse(hostedRotateResponse())
      })

    const result = await runOuroCli([
      "account",
      "ensure",
      "--agent",
      "Slugger",
      "--rotate-missing-mail-keys",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))

    expect(fetchMock).toHaveBeenCalledTimes(2)
    expect(result).toContain("private mail keys were not printed")
    expect(result).not.toContain(HOSTED_ROTATED_NATIVE_KEY)
    const mailroom = readRuntimeSecret("Slugger").config.mailroom as Record<string, unknown>
    expect(mailroom.registryRevision).toBe("1:1:900")
    expect(mailroom.privateKeys).toEqual({
      mail_slugger_native_rotated: HOSTED_ROTATED_NATIVE_KEY,
    })
  })

  it("rotates a missing native hosted key through connect mail ", async () => {
    emitTestEvent("provider cli hosted mail control rotates native key through connect")
    const bundlesRoot = makeTempDir("provider-cli-hosted-rotate-native-connect-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-rotate-native-connect-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger", {
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      privateKeys: {},
    })
    fetchMock
      .mockImplementationOnce(async (input: RequestInfo | URL, init?: RequestInit) => {
        expectHostedEnsureRequest(input, init, {
          agentId: "Slugger",
        })
        return mockJsonResponse(hostedEnsureResponse({
          addedMailbox: false,
            generatedPrivateKeys: {},
        }))
      })
      .mockImplementationOnce(async (input: RequestInfo | URL, init?: RequestInit) => {
        expectHostedRotateRequest(input, init, {
          agentId: "Slugger",
          rotateMailbox: true,
          reason: "missing private mail keys in agent vault",
        })
        return mockJsonResponse(hostedRotateResponse({
          generatedPrivateKeys: {
            mail_slugger_native_rotated: HOSTED_ROTATED_NATIVE_KEY,
          },
          publicRegistry: {
            kind: "azure-blob",
            azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
            container: "mailroom",
            blob: "registry/mailroom.json",
            domain: "ouro.bot",
            revision: "1:0:901",
          },
        }))
      })

    const result = await runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
      "--rotate-missing-mail-keys",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))

    expect(fetchMock).toHaveBeenCalledTimes(2)
    expect(result).toContain("Agent Mail connected for Slugger")
    const mailroom = readRuntimeSecret("Slugger").config.mailroom as Record<string, unknown>
    expect(mailroom).not.toHaveProperty("sourceAlias")
    expect(mailroom.registryRevision).toBe("1:0:901")
    expect(mailroom.privateKeys).toEqual({
      mail_slugger_native_rotated: HOSTED_ROTATED_NATIVE_KEY,
    })
  })

  it("fails hosted Mail setup before network calls when the control token is missing", async () => {
    emitTestEvent("provider cli hosted mail control missing token")
    const bundlesRoot = makeTempDir("provider-cli-hosted-missing-token-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-missing-token-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeRuntimeConfig("Slugger", {
      workSubstrate: {
        mode: "hosted",
        mailControl: {
          url: HOSTED_MAIL_CONTROL_URL,
        },
      },
    })

    await expect(runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))).rejects.toThrow("requires url and token")
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it("fails hosted Mail setup before network calls when the Mail Control config is missing", async () => {
    emitTestEvent("provider cli hosted mail control missing config")
    const bundlesRoot = makeTempDir("provider-cli-hosted-missing-config-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-missing-config-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeRuntimeConfig("Slugger", {
      workSubstrate: {
        mode: "hosted",
      },
    })

    await expect(runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))).rejects.toThrow("requires url and token")
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it("stops hosted Mail setup before network calls when the runtime vault is locked", async () => {
    emitTestEvent("provider cli hosted mail control locked vault")
    const bundlesRoot = makeTempDir("provider-cli-hosted-locked-vault-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-locked-vault-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const originalGet = mockVaultDeps.rawSecrets.get.bind(mockVaultDeps.rawSecrets)
    mockVaultDeps.rawSecrets.get = ((key: string) => {
      if (key === "Slugger:runtime/config") throw new Error("vault locked for runtime/config")
      return originalGet(key)
    }) as typeof mockVaultDeps.rawSecrets.get

    try {
      await expect(runOuroCli([
        "connect",
        "mail",
        "--agent",
        "Slugger",
      ], makeCliDeps(homeDir, bundlesRoot, {
        now: () => Date.parse(NOW),
        detectMode: () => "production",
      }))).rejects.toThrow("vault locked for runtime/config")
      expect(fetchMock).not.toHaveBeenCalled()
    } finally {
      mockVaultDeps.rawSecrets.get = originalGet as typeof mockVaultDeps.rawSecrets.get
    }
  })

  it("uses the hosted Mail Control admin token fallback for native-only setup", async () => {
    emitTestEvent("provider cli hosted mail control admin token")
    const bundlesRoot = makeTempDir("provider-cli-hosted-admin-token-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-admin-token-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeRuntimeConfig("Slugger", {
      workSubstrate: {
        mode: "hosted",
        mailControl: {
          url: `${HOSTED_MAIL_CONTROL_URL}///`,
          adminToken: HOSTED_MAIL_CONTROL_TOKEN,
        },
      },
    })
    fetchMock.mockImplementationOnce(async (input: RequestInfo | URL, init?: RequestInit) => {
      expectHostedEnsureRequest(input, init, {
        agentId: "Slugger",
      })
      return mockJsonResponse({
        ok: true,
        generatedPrivateKeys: {
          mail_slugger_native: HOSTED_NATIVE_KEY,
        },
        mailbox: {
          keyId: "mail_slugger_native",
          canonicalAddress: "slugger@ouro.bot",
        },
        publicRegistry: {
          kind: "azure-blob",
          azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
          container: "mailroom",
          blob: "registry/mailroom.json",
          domain: "ouro.bot",
          revision: "1:0:601",
        },
        blobStore: {
          kind: "azure-blob",
          azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
          container: "mailroom",
        },
      })
    })

    const result = await runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))

    expect(result).toContain("mailbox: slugger@ouro.bot")
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(readRuntimeSecret("Slugger").config.mailroom).toEqual(expect.objectContaining({
      mode: "hosted",
      registryRevision: "1:0:601",
      privateKeys: {
        mail_slugger_native: HOSTED_NATIVE_KEY,
      },
    }))
  })

  it("surfaces hosted Mail Control outages with actor-runnable repair context", async () => {
    emitTestEvent("provider cli hosted mail control outage")
    const bundlesRoot = makeTempDir("provider-cli-hosted-outage-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-outage-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger")
    fetchMock.mockResolvedValueOnce(mockJsonResponse({
      ok: false,
      error: "registry offline",
    }, {
      ok: false,
      status: 503,
      statusText: "Service Unavailable",
    }))

    await expect(runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))).rejects.toThrow("hosted Mail Control ensure failed (503): registry offline")
  })

  it("uses Mail Control status text when hosted errors omit a response body reason", async () => {
    emitTestEvent("provider cli hosted mail control status text")
    const bundlesRoot = makeTempDir("provider-cli-hosted-status-text-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-status-text-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger")
    fetchMock.mockResolvedValueOnce(mockJsonResponse({ ok: false }, {
      ok: false,
      status: 502,
      statusText: "Bad Gateway",
    }))

    await expect(runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))).rejects.toThrow("hosted Mail Control ensure failed (502): Bad Gateway")
  })

  it("rejects malformed hosted Mail Control responses before storing partial config", async () => {
    emitTestEvent("provider cli hosted mail control malformed")
    const bundlesRoot = makeTempDir("provider-cli-hosted-malformed-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-malformed-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger")
    fetchMock.mockResolvedValueOnce(mockJsonResponse({
      ok: true,
      mailboxAddress: "slugger@ouro.bot",
      generatedPrivateKeys: {
        mail_slugger_native: HOSTED_NATIVE_KEY,
      },
      mailbox: {
        keyId: "mail_slugger_native",
        canonicalAddress: "slugger@ouro.bot",
      },
    }))

    await expect(runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))).rejects.toThrow("publicRegistry")
    expect(readRuntimeSecret("Slugger").config.mailroom).toBeUndefined()
  })

  it("rejects hosted Mail Control responses missing the mailbox record before storing partial config", async () => {
    emitTestEvent("provider cli hosted mail control missing mailbox")
    const bundlesRoot = makeTempDir("provider-cli-hosted-missing-mailbox-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-missing-mailbox-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger")
    fetchMock.mockResolvedValueOnce(mockJsonResponse(hostedEnsureResponse({
      mailboxAddress: undefined,
      mailbox: undefined,
      generatedPrivateKeys: {},
    })))

    await expect(runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))).rejects.toThrow("mailbox")
    expect(readRuntimeSecret("Slugger").config.mailroom).toBeUndefined()
  })

  it("rejects hosted Mail Control responses missing required Blob text before storing partial config", async () => {
    emitTestEvent("provider cli hosted mail control missing blob text")
    const bundlesRoot = makeTempDir("provider-cli-hosted-missing-blob-text-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-missing-blob-text-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger")
    fetchMock.mockResolvedValueOnce(mockJsonResponse(hostedEnsureResponse({
      blobStore: {
        kind: "azure-blob",
        azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      },
    })))

    await expect(runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))).rejects.toThrow("blobStore.container")
    expect(readRuntimeSecret("Slugger").config.mailroom).toBeUndefined()
  })

  it("accepts native-only hosted repairs from public mailbox records when no new key map is returned", async () => {
    emitTestEvent("provider cli hosted mail control native-only repair")
    const bundlesRoot = makeTempDir("provider-cli-hosted-native-repair-bundles")
    const homeDir = makeTempDir("provider-cli-hosted-native-repair-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeHostedWorkSubstrateConfig("Slugger", {
      mode: "hosted",
      mailboxAddress: "slugger@ouro.bot",
      azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
      azureContainer: "mailroom",
      privateKeys: {
        mail_slugger_native: HOSTED_NATIVE_KEY,
      },
    })
    fetchMock.mockResolvedValueOnce(mockJsonResponse({
      ok: true,
      addedMailbox: false,
      mailbox: {
        keyId: "mail_slugger_native",
        canonicalAddress: "slugger@ouro.bot",
      },
      publicRegistry: {
        kind: "azure-blob",
        azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
        container: "mailroom",
        blob: "registry/mailroom.json",
        domain: "ouro.bot",
        revision: "1:0:600",
      },
      blobStore: {
        kind: "azure-blob",
        azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
        container: "mailroom",
      },
    }))

    const result = await runOuroCli([
      "connect",
      "mail",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      detectMode: () => "production",
    }))

    expect(result).toContain("mailbox: slugger@ouro.bot")
    const mailroom = readRuntimeSecret("Slugger").config.mailroom as Record<string, unknown>
    expect(mailroom).toEqual(expect.objectContaining({
      mailboxAddress: "slugger@ouro.bot",
      registryRevision: "1:0:600",
      privateKeys: {
        mail_slugger_native: HOSTED_NATIVE_KEY,
      },
    }))
  })

  it("ensures the agent work substrate account through one command", async () => {
    emitTestEvent("provider cli account ensure")
    const bundlesRoot = makeTempDir("provider-cli-account-ensure-bundles")
    const homeDir = makeTempDir("provider-cli-account-ensure-home")
    writeAgentConfig(bundlesRoot, "Nova")
    const result = await runOuroCli(["account", "ensure", "--agent", "Nova"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
    }))

    expect(result).toContain("Ouro work substrate ready for Nova")
    expect(result).toContain("vault: runtime/config")
    expect(result).toContain("mailbox: nova@ouro.bot")
    const stored = readRuntimeSecret("Nova")
    expect(stored.config.mailroom).toEqual(expect.objectContaining({
      mailboxAddress: "nova@ouro.bot",
    }))
    expect(readAgentConfig(bundlesRoot, "Nova").senses).toMatchObject({
      mail: { enabled: true },
    })

    writeAgentConfig(bundlesRoot, "Synced")
    updateAgentConfig(bundlesRoot, "Synced", (config) => {
      config.sync = { enabled: true, remote: "origin" }
    })
    const synced = await runOuroCli(["account", "ensure", "--agent", "Synced"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
    }))
    expect(synced).toContain("mailbox: synced@ouro.bot")
    expect(synced).toContain("bundle sync: could not push bundle changes")
  })

  it("stops Mail setup before overwriting unreadable runtime credentials", async () => {
    emitTestEvent("provider cli connect mail unreadable runtime")
    const bundlesRoot = makeTempDir("provider-cli-connect-mail-unreadable-bundles")
    const homeDir = makeTempDir("provider-cli-connect-mail-unreadable-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/config", "{")
    await expect(runOuroCli(["connect", "mail", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot)))
      .rejects.toThrow("cannot read existing runtime credentials")
  })

  it("stops Mail setup when an existing registry is malformed", async () => {
    emitTestEvent("provider cli connect mail malformed registry")
    const bundlesRoot = makeTempDir("provider-cli-connect-mail-malformed-registry-bundles")
    const homeDir = makeTempDir("provider-cli-connect-mail-malformed-registry-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const mailStateDir = path.join(agentRoot(bundlesRoot, "Slugger"), "state", "mailroom")
    fs.mkdirSync(mailStateDir, { recursive: true })
    const registryPath = path.join(mailStateDir, "registry.json")
    fs.writeFileSync(registryPath, JSON.stringify({ schemaVersion: 1 }), "utf-8")
    writeRuntimeConfig("Slugger", {
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        registryPath,
        storePath: mailStateDir,
        privateKeys: { mail_slugger_native: "secret" },
      },
    })

    await expect(runOuroCli(["connect", "mail", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => "",
    }))).rejects.toThrow("is not a valid Mailroom registry")
  })

  it("backfills hosted mail indexes through the Mail CLI", async () => {
    emitTestEvent("provider cli mail backfill indexes")
    const bundlesRoot = makeTempDir("provider-cli-mail-backfill-bundles")
    const homeDir = makeTempDir("provider-cli-mail-backfill-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const backfillMessageIndexes = vi.fn(async () => 16616)
    const refreshSpy = vi.spyOn(runtimeCredentials, "refreshRuntimeCredentialConfig").mockResolvedValue({
      ok: true,
      itemPath: "vault:Slugger:runtime/config",
      config: { mailroom: {} },
      revision: "runtime_test_backfill",
      updatedAt: NOW,
    })
    const readerSpy = vi.spyOn(mailroomReader, "resolveMailroomReader").mockReturnValue({
      ok: true,
      agentName: "Slugger",
      config: {
        mailboxAddress: "slugger@ouro.bot",
        azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
        azureContainer: "mailroom",
        privateKeys: { mail_slugger_primary: "secret" },
      },
      store: { backfillMessageIndexes } as any,
      storeKind: "azure-blob",
      storeLabel: `${HOSTED_BLOB_ACCOUNT_URL}/mailroom`,
    })

    const result = await runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
      "--foreground",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("Backfilled hosted mail indexes for Slugger")
    expect(result).toContain(`store: ${HOSTED_BLOB_ACCOUNT_URL}/mailroom`)
    expect(result).toContain("indexed: 16616")
    expect(refreshSpy).toHaveBeenCalledWith("Slugger", { preserveCachedOnFailure: true })
    expect(backfillMessageIndexes).toHaveBeenCalledWith("Slugger", expect.any(Function))

    refreshSpy.mockRestore()
    readerSpy.mockRestore()
  })

  it("treats local mail stores as a no-op for hosted index backfill", async () => {
    emitTestEvent("provider cli mail backfill local noop")
    const bundlesRoot = makeTempDir("provider-cli-mail-backfill-local-bundles")
    const homeDir = makeTempDir("provider-cli-mail-backfill-local-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const refreshSpy = vi.spyOn(runtimeCredentials, "refreshRuntimeCredentialConfig").mockResolvedValue({
      ok: true,
      itemPath: "vault:Slugger:runtime/config",
      config: { mailroom: {} },
      revision: "runtime_test_backfill_local",
      updatedAt: NOW,
    })
    const readerSpy = vi.spyOn(mailroomReader, "resolveMailroomReader").mockReturnValue({
      ok: true,
      agentName: "Slugger",
      config: {
        mailboxAddress: "slugger@ouro.bot",
        storePath: "/tmp/mailroom",
        privateKeys: { mail_slugger_primary: "secret" },
      },
      store: {} as any,
      storeKind: "file",
      storeLabel: "/tmp/mailroom",
    })

    const result = await runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
      "--foreground",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("Hosted mail index backfill not needed for Slugger")
    expect(result).toContain("local file Mailroom store")

    refreshSpy.mockRestore()
    readerSpy.mockRestore()
  })

  it("surfaces runtime-config refresh failures during hosted index backfill", async () => {
    emitTestEvent("provider cli mail backfill runtime refresh failure")
    const bundlesRoot = makeTempDir("provider-cli-mail-backfill-runtime-bundles")
    const homeDir = makeTempDir("provider-cli-mail-backfill-runtime-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const refreshSpy = vi.spyOn(runtimeCredentials, "refreshRuntimeCredentialConfig").mockResolvedValue({
      ok: false,
      reason: "missing",
      itemPath: "vault:Slugger:runtime/config",
      error: "no runtime credentials stored at vault:Slugger:runtime/config",
    })

    await expect(runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
      "--foreground",
    ], makeCliDeps(homeDir, bundlesRoot))).rejects.toThrow(
      "cannot read Mailroom config from vault:Slugger:runtime/config: no runtime credentials stored at vault:Slugger:runtime/config",
    )

    refreshSpy.mockRestore()
  })

  it("surfaces Mailroom reader and repair-shape failures during hosted index backfill", async () => {
    emitTestEvent("provider cli mail backfill failure")
    const bundlesRoot = makeTempDir("provider-cli-mail-backfill-failure-bundles")
    const homeDir = makeTempDir("provider-cli-mail-backfill-failure-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const refreshSpy = vi.spyOn(runtimeCredentials, "refreshRuntimeCredentialConfig").mockResolvedValue({
      ok: true,
      itemPath: "vault:Slugger:runtime/config",
      config: { mailroom: {} },
      revision: "runtime_test_backfill_failure",
      updatedAt: NOW,
    })
    const readerSpy = vi.spyOn(mailroomReader, "resolveMailroomReader")
    readerSpy.mockReturnValueOnce({
      ok: false,
      agentName: "Slugger",
      reason: "misconfigured",
      error: "AUTH_REQUIRED:mailroom -- synthetic backfill failure",
    }).mockReturnValueOnce({
      ok: true,
      agentName: "Slugger",
      config: {
        mailboxAddress: "slugger@ouro.bot",
        azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
        azureContainer: "mailroom",
        privateKeys: { mail_slugger_primary: "secret" },
      },
      store: {} as any,
      storeKind: "azure-blob",
      storeLabel: `${HOSTED_BLOB_ACCOUNT_URL}/mailroom`,
    })

    await expect(runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
      "--foreground",
    ], makeCliDeps(homeDir, bundlesRoot))).rejects.toThrow("AUTH_REQUIRED:mailroom -- synthetic backfill failure")

    await expect(runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
      "--foreground",
    ], makeCliDeps(homeDir, bundlesRoot))).rejects.toThrow("does not expose index backfill")

    refreshSpy.mockRestore()
    readerSpy.mockRestore()
  })

  it("explains when this runtime cannot launch background mail commands", async () => {
    emitTestEvent("provider cli mail background unavailable")
    const bundlesRoot = makeTempDir("provider-cli-mail-background-unavailable-bundles")
    const homeDir = makeTempDir("provider-cli-mail-background-unavailable-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot))).rejects.toThrow(
      "background CLI launch is not available in this runtime",
    )
  })

  it("records a failed background launch when detached spawn throws", async () => {
    emitTestEvent("provider cli mail background spawn failure")
    const bundlesRoot = makeTempDir("provider-cli-mail-background-spawn-failure-bundles")
    const homeDir = makeTempDir("provider-cli-mail-background-spawn-failure-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const spawnBackgroundCli = vi.fn(async () => {
      throw new Error("background spawn failed")
    })

    await expect(runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, { spawnBackgroundCli } as Partial<OuroCliDeps>))).rejects.toThrow(
      "background spawn failed",
    )

    const operationsDir = path.join(agentRoot(bundlesRoot, "Slugger"), "state", "background-operations")
    const operationFiles = fs.readdirSync(operationsDir).filter((entry) => entry.endsWith(".json"))
    expect(operationFiles).toHaveLength(1)
    const record = JSON.parse(fs.readFileSync(path.join(operationsDir, operationFiles[0]!), "utf-8")) as {
      status: string
      summary: string
      error?: { message: string }
      remediation?: string[]
    }
    expect(record.status).toBe("failed")
    expect(record.summary).toBe("mail index repair could not be started")
    expect(record.error).toEqual({ message: "background spawn failed" })
    expect(record.remediation).toEqual(["retry the command once the local runtime is healthy"])
  })

  it("records non-Error background launch failures without crashing the formatter", async () => {
    emitTestEvent("provider cli mail background spawn failure string")
    const bundlesRoot = makeTempDir("provider-cli-mail-background-spawn-failure-string-bundles")
    const homeDir = makeTempDir("provider-cli-mail-background-spawn-failure-string-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const spawnBackgroundCli = vi.fn(async () => {
      throw "spawn broke"
    })

    await expect(runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, { spawnBackgroundCli } as Partial<OuroCliDeps>))).rejects.toThrow(
      "spawn broke",
    )

    const operationsDir = path.join(agentRoot(bundlesRoot, "Slugger"), "state", "background-operations")
    const operationFiles = fs.readdirSync(operationsDir).filter((entry) => entry.endsWith(".json"))
    const record = JSON.parse(fs.readFileSync(path.join(operationsDir, operationFiles[0]!), "utf-8")) as {
      error?: { message: string }
    }
    expect(record.error).toEqual({ message: "spawn broke" })
  })

  it("falls back to the freshest outward target when no MCP session is live", async () => {
    emitTestEvent("provider cli mail import completion fallback wake")
    const bundlesRoot = makeTempDir("provider-cli-mail-import-operation-fallback-bundles")
    const homeDir = makeTempDir("provider-cli-mail-import-operation-fallback-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const sluggerRoot = agentRoot(bundlesRoot, "Slugger")
    writeJson(path.join(sluggerRoot, "friends", "friend-phone.json"), {
      id: "friend-phone",
      name: "Phone User",
      trustLevel: "friend",
    })
    writeJson(path.join(sluggerRoot, "state", "sessions", "friend-phone", "bluebubbles", "chat-any.json"), {
      state: { lastFriendActivityAt: recentIso(1) },
      messages: [{ role: "user", content: "text me if mail work changes" }],
    })
    const refreshSpy = vi.spyOn(runtimeCredentials, "refreshRuntimeCredentialConfig").mockResolvedValue({
      ok: true,
      itemPath: "vault:Slugger:runtime/config",
      config: { mailroom: {} },
      revision: "runtime_test_backfill_local_tracked",
      updatedAt: NOW,
    })
    const readerSpy = vi.spyOn(mailroomReader, "resolveMailroomReader").mockReturnValue({
      ok: true,
      agentName: "Slugger",
      config: {
        mailboxAddress: "slugger@ouro.bot",
        storePath: "/tmp/mailroom",
        privateKeys: { mail_slugger_primary: "secret" },
      },
      store: {} as any,
      storeKind: "file",
      storeLabel: "/tmp/mailroom",
    })

    const sendCommand = vi.fn(async () => ({ ok: true, message: "ok" }))
    const result = await runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
      "--foreground",
      "--operation-id",
      "op_mail_backfill_complete_fallback",
    ], makeCliDeps(homeDir, bundlesRoot, { sendCommand }))

    expect(result).toContain("Hosted mail index backfill not needed for Slugger")
    expectMailOperationPrivateWake(sendCommand, { operationId: "op_mail_backfill_complete_fallback" })
    const phonePending = readPendingMessages(sluggerRoot, "friend-phone", "bluebubbles", "chat-any")
    expect(phonePending).toHaveLength(1)
    expect(phonePending[0]?.content).toContain("mail index repair finished.")
    expect(phonePending[0]?.content).toContain("operation: op_mail_backfill_complete_fallback")
    refreshSpy.mockRestore()
    readerSpy.mockRestore()
  })

  it("still completes a tracked foreground mail operation when the wake send fails", async () => {
    emitTestEvent("provider cli mail import completion wake degraded")
    const bundlesRoot = makeTempDir("provider-cli-mail-import-operation-degraded-bundles")
    const homeDir = makeTempDir("provider-cli-mail-import-operation-degraded-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const refreshSpy = vi.spyOn(runtimeCredentials, "refreshRuntimeCredentialConfig").mockResolvedValue({
      ok: true,
      itemPath: "vault:Slugger:runtime/config",
      config: { mailroom: {} },
      revision: "runtime_test_backfill_local_tracked",
      updatedAt: NOW,
    })
    const readerSpy = vi.spyOn(mailroomReader, "resolveMailroomReader").mockReturnValue({
      ok: true,
      agentName: "Slugger",
      config: {
        mailboxAddress: "slugger@ouro.bot",
        storePath: "/tmp/mailroom",
        privateKeys: { mail_slugger_primary: "secret" },
      },
      store: {} as any,
      storeKind: "file",
      storeLabel: "/tmp/mailroom",
    })

    const sendCommand = vi.fn(async () => {
      throw new Error("socket unavailable")
    })
    const result = await runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
      "--foreground",
      "--operation-id",
      "op_mail_backfill_complete_degraded",
    ], makeCliDeps(homeDir, bundlesRoot, { sendCommand }))

    expect(result).toContain("Hosted mail index backfill not needed for Slugger")
    const record = JSON.parse(fs.readFileSync(
      path.join(agentRoot(bundlesRoot, "Slugger"), "state", "background-operations", "op_mail_backfill_complete_degraded.json"),
      "utf-8",
    )) as { status: string }
    expect(record.status).toBe("succeeded")
    expectMailOperationPrivateWake(sendCommand, { operationId: "op_mail_backfill_complete_degraded" })
    refreshSpy.mockRestore()
    readerSpy.mockRestore()
  })

  it("still completes a tracked foreground mail operation when outward notification resolution fails", async () => {
    emitTestEvent("provider cli mail import completion target-resolution degraded")
    const bundlesRoot = makeTempDir("provider-cli-mail-import-operation-target-resolution-bundles")
    const homeDir = makeTempDir("provider-cli-mail-import-operation-target-resolution-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const refreshSpy = vi.spyOn(runtimeCredentials, "refreshRuntimeCredentialConfig").mockResolvedValue({
      ok: true,
      itemPath: "vault:Slugger:runtime/config",
      config: { mailroom: {} },
      revision: "runtime_test_backfill_local_tracked",
      updatedAt: NOW,
    })
    const readerSpy = vi.spyOn(mailroomReader, "resolveMailroomReader").mockReturnValue({
      ok: true,
      agentName: "Slugger",
      config: {
        mailboxAddress: "slugger@ouro.bot",
        storePath: "/tmp/mailroom",
        privateKeys: { mail_slugger_primary: "secret" },
      },
      store: {} as any,
      storeKind: "file",
      storeLabel: "/tmp/mailroom",
    })

    const activitySpy = vi.spyOn(sessionActivity, "listSessionActivity").mockImplementation(() => {
      throw new Error("session scan unavailable")
    })
    const sendCommand = vi.fn(async () => ({ ok: true, message: "ok" }))
    const result = await runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
      "--foreground",
      "--operation-id",
      "op_mail_backfill_complete_target_resolution_degraded",
    ], makeCliDeps(homeDir, bundlesRoot, { sendCommand }))

    expect(result).toContain("Hosted mail index backfill not needed for Slugger")
    const record = JSON.parse(fs.readFileSync(
      path.join(agentRoot(bundlesRoot, "Slugger"), "state", "background-operations", "op_mail_backfill_complete_target_resolution_degraded.json"),
      "utf-8",
    )) as { status: string }
    expect(record.status).toBe("succeeded")
    expectMailOperationPrivateWake(sendCommand, { operationId: "op_mail_backfill_complete_target_resolution_degraded" })

    activitySpy.mockRestore()
    refreshSpy.mockRestore()
    readerSpy.mockRestore()
  })

  it("records tracked foreground backfill failures and wakes the agent immediately", async () => {
    emitTestEvent("provider cli mail backfill failure wake")
    const bundlesRoot = makeTempDir("provider-cli-mail-backfill-operation-bundles")
    const homeDir = makeTempDir("provider-cli-mail-backfill-operation-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const sluggerRoot = agentRoot(bundlesRoot, "Slugger")
    writeJson(path.join(sluggerRoot, "friends", "friend-mcp.json"), {
      id: "friend-mcp",
      name: "Dev Tool User",
      trustLevel: "friend",
    })
    writeJson(path.join(sluggerRoot, "state", "sessions", "friend-mcp", "mcp", "session-2.json"), {
      state: { lastFriendActivityAt: recentIso(2) },
      messages: [{ role: "user", content: "watch the repair" }],
    })

    const refreshSpy = vi.spyOn(runtimeCredentials, "refreshRuntimeCredentialConfig").mockResolvedValue({
      ok: true,
      itemPath: "vault:Slugger:runtime/config",
      config: { mailroom: {} },
      revision: "runtime_test_backfill_operation_failure",
      updatedAt: NOW,
    })
    const readerSpy = vi.spyOn(mailroomReader, "resolveMailroomReader").mockReturnValue({
      ok: true,
      agentName: "Slugger",
      config: {
        mailboxAddress: "slugger@ouro.bot",
        azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
        azureContainer: "mailroom",
        privateKeys: { mail_slugger_primary: "secret" },
      },
      store: {
        backfillMessageIndexes: vi.fn(async () => {
          throw new Error("hosted message index backfill incomplete after indexing 16583 message(s)")
        }),
      } as any,
      storeKind: "azure-blob",
      storeLabel: `${HOSTED_BLOB_ACCOUNT_URL}/mailroom`,
    })
    const sendCommand = vi.fn(async () => ({ ok: true, message: "ok" }))

    await expect(runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
      "--foreground",
      "--operation-id",
      "op_mail_backfill_fail",
    ], makeCliDeps(homeDir, bundlesRoot, { sendCommand }))).rejects.toThrow(
      "hosted message index backfill incomplete after indexing 16583 message(s)",
    )

    const record = JSON.parse(fs.readFileSync(
      path.join(agentRoot(bundlesRoot, "Slugger"), "state", "background-operations", "op_mail_backfill_fail.json"),
      "utf-8",
    )) as { status: string; error?: { message: string } }
    expect(record.status).toBe("failed")
    expect(record.error).toEqual({
      message: "hosted message index backfill incomplete after indexing 16583 message(s)",
    })
    expectMailOperationPrivateWake(sendCommand, {
      operationId: "op_mail_backfill_fail",
      status: "failed",
    })
    const mcpPending = readPendingMessages(sluggerRoot, "friend-mcp", "mcp", "session-2")
    expect(mcpPending).toHaveLength(1)
    expect(mcpPending[0]?.content).toContain("mail index repair failed.")
    expect(mcpPending[0]?.content).toContain("hosted mail index repair failed")
    expect(mcpPending[0]?.content).toContain("hosted message index backfill incomplete after indexing 16583 message(s)")

    refreshSpy.mockRestore()
    readerSpy.mockRestore()
  })

  it("starts hosted mail index repair as a background operation by default", async () => {
    emitTestEvent("provider cli mail backfill background launch")
    const bundlesRoot = makeTempDir("provider-cli-mail-backfill-background-bundles")
    const homeDir = makeTempDir("provider-cli-mail-backfill-background-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const spawnBackgroundCli = vi.fn(async () => ({ pid: 54321 }))
    const result = await runOuroCli([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, { spawnBackgroundCli } as Partial<OuroCliDeps>))

    expect(result).toContain("Started background mail index repair for Slugger")
    expect(spawnBackgroundCli).toHaveBeenCalledTimes(1)
    expect(spawnBackgroundCli.mock.calls[0]?.[0]).toEqual(expect.arrayContaining([
      "mail",
      "backfill-indexes",
      "--agent",
      "Slugger",
      "--foreground",
      "--operation-id",
    ]))

    const operationsDir = path.join(agentRoot(bundlesRoot, "Slugger"), "state", "background-operations")
    const operationFiles = fs.readdirSync(operationsDir).filter((entry) => entry.endsWith(".json"))
    expect(operationFiles).toHaveLength(1)
    const record = JSON.parse(fs.readFileSync(path.join(operationsDir, operationFiles[0]!), "utf-8")) as {
      kind: string
      status: string
      summary: string
    }
    expect(record.kind).toBe("mail.backfill-indexes")
    expect(record.status).toBe("queued")
    expect(record.summary).toBe("queued hosted mail index repair")
  })

  it("tracks successful hosted backfill progress and wakes the agent on completion", async () => {
    emitTestEvent("provider cli mail backfill completion wake")
    const bundlesRoot = makeTempDir("provider-cli-mail-backfill-success-bundles")
    const homeDir = makeTempDir("provider-cli-mail-backfill-success-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const refreshSpy = vi.spyOn(runtimeCredentials, "refreshRuntimeCredentialConfig").mockResolvedValue({
      ok: true,
      itemPath: "vault:Slugger:runtime/config",
      config: { mailroom: {} },
      revision: "runtime_test_backfill_operation_success",
      updatedAt: NOW,
    })
    const backfillMessageIndexes = vi.fn(async (_agentId?: string, onProgress?: (progress: {
      scanned: number
      indexed: number
      failures: number
      total: number
    }) => void) => {
      onProgress?.({
        scanned: 10,
        indexed: 7,
        failures: 0,
        total: 12,
      })
      return 12
    })
    const readerSpy = vi.spyOn(mailroomReader, "resolveMailroomReader").mockReturnValue({
      ok: true,
      agentName: "Slugger",
      config: {
        mailboxAddress: "slugger@ouro.bot",
        azureAccountUrl: HOSTED_BLOB_ACCOUNT_URL,
        azureContainer: "mailroom",
        privateKeys: { mail_slugger_primary: "secret" },
      },
      store: { backfillMessageIndexes } as any,
      storeKind: "azure-blob",
      storeLabel: `${HOSTED_BLOB_ACCOUNT_URL}/mailroom`,
    })
    const sendCommand = vi.fn(async () => ({ ok: true, message: "ok" }))

    try {
      const result = await runOuroCli([
        "mail",
        "backfill-indexes",
        "--agent",
        "Slugger",
        "--foreground",
        "--operation-id",
        "op_mail_backfill_complete",
      ], makeCliDeps(homeDir, bundlesRoot, { sendCommand }))

      expect(result).toContain("Backfilled hosted mail indexes for Slugger")
      const record = JSON.parse(fs.readFileSync(
        path.join(agentRoot(bundlesRoot, "Slugger"), "state", "background-operations", "op_mail_backfill_complete.json"),
        "utf-8",
      )) as { status: string; progress?: Record<string, unknown>; result?: Record<string, unknown> }
      expect(record.status).toBe("succeeded")
      expect(record.progress).toEqual({
        current: 10,
        total: 12,
        unit: "blobs",
      })
      expect(record.result).toEqual({
        indexed: 12,
        store: `${HOSTED_BLOB_ACCOUNT_URL}/mailroom`,
      })
      expectMailOperationPrivateWake(sendCommand, {
        operationId: "op_mail_backfill_complete",
      })
    } finally {
      refreshSpy.mockRestore()
      readerSpy.mockRestore()
    }
  })

  it("records non-Error tracked foreground mail failures without losing wakeability", async () => {
    emitTestEvent("provider cli mail backfill tracked failure string")
    const bundlesRoot = makeTempDir("provider-cli-mail-backfill-operation-failure-string-bundles")
    const homeDir = makeTempDir("provider-cli-mail-backfill-operation-failure-string-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const refreshSpy = vi.spyOn(runtimeCredentials, "refreshRuntimeCredentialConfig").mockResolvedValue({
      ok: true,
      itemPath: "vault:Slugger:runtime/config",
      config: { mailroom: {} },
      revision: "runtime_test_backfill_failure_string",
      updatedAt: NOW,
    })
    const readerSpy = vi.spyOn(mailroomReader, "resolveMailroomReader").mockImplementation(() => {
      throw "reader exploded"
    })
    const sendCommand = vi.fn(async () => ({ ok: true, message: "ok" }))

    try {
      await expect(runOuroCli([
        "mail",
        "backfill-indexes",
        "--agent",
        "Slugger",
        "--foreground",
        "--operation-id",
        "op_mail_backfill_fail_string",
      ], makeCliDeps(homeDir, bundlesRoot, { sendCommand }))).rejects.toBe("reader exploded")

      const record = JSON.parse(fs.readFileSync(
        path.join(agentRoot(bundlesRoot, "Slugger"), "state", "background-operations", "op_mail_backfill_fail_string.json"),
        "utf-8",
      )) as { status: string; error?: { message: string } }
      expect(record.status).toBe("failed")
      expect(record.error).toEqual({ message: "reader exploded" })
      expectMailOperationPrivateWake(sendCommand, {
        operationId: "op_mail_backfill_fail_string",
        status: "failed",
      })
    } finally {
      refreshSpy.mockRestore()
      readerSpy.mockRestore()
    }
  })

  it("ouro use writes the selected agent.json provider lane after a successful live check", async () => {
    emitTestEvent("provider cli use writes agent provider selection")
    const bundlesRoot = makeTempDir("provider-cli-bundles")
    const homeDir = makeTempDir("provider-cli-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockImplementation(async (_provider, _config, options) => {
      await options?.onAttemptStart?.(1, 3)
      return { ok: true, message: "ok", attempts: 1 }
    })

    const deps = makeCliDeps(homeDir, bundlesRoot)
    const result = await runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
    ], deps)

    expect(result).toContain("Slugger inner")
    expect(result).toContain("minimax")
    expect(result).toContain("MiniMax-M2.5")
    expect(result).toContain("ready")
    const output = (deps as OuroCliDeps & { _output: string[] })._output.join("\n")
    expect(output).toContain("... reading minimax credentials")
    expect(output).toContain("reading vault items for Slugger...")
    expect(output).toContain("✓ reading minimax credentials")
    expect(output).toContain("... checking minimax / MiniMax-M2.5")
    expect(output).toContain("checking minimax / MiniMax-M2.5 (attempt 1 of 3)")
    expect(output).toContain("✓ checking minimax / MiniMax-M2.5")
    expect(mockPingProvider).toHaveBeenCalledWith("minimax", { apiKey: "minimax-secret" }, expect.anything())

    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.lanes.inner).toMatchObject({
      provider: "minimax",
      model: "MiniMax-M2.5",
      source: "agent.json",
    })
  })

  it("ouro use reports bundle sync when provider selection mutates a sync-enabled bundle", async () => {
    emitTestEvent("provider cli use bundle sync")
    const bundlesRoot = makeTempDir("provider-cli-use-sync-bundles")
    const homeDir = makeTempDir("provider-cli-use-sync-home")
    const root = agentRoot(bundlesRoot, "Slugger")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(root, agentProviderSelection())
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.sync = { enabled: true, remote: "origin" }
    })
    initBundleGit(root)
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockResolvedValue({ ok: true, message: "ok", attempts: 1 })

    const result = await runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("Slugger inner minimax / MiniMax-M2.5: ready")
    expect(result).toContain("bundle sync: ran post-change sync (remote: origin)")
    expect(execFileSync("git", ["status", "--porcelain"], { cwd: root, stdio: "pipe" }).toString().trim()).toBe("")
  })

  it("ouro use writes agent.json provider lanes when no prior lane override exists", async () => {
    emitTestEvent("provider cli use bootstraps agent provider selection")
    const bundlesRoot = makeTempDir("provider-cli-bootstrap-state-bundles")
    const homeDir = makeTempDir("provider-cli-bootstrap-state-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockResolvedValue({ ok: true, message: "ok" })

    const result = await runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("ready")
    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.lanes.inner).toMatchObject({
      provider: "minimax",
      model: "MiniMax-M2.5",
      source: "agent.json",
    })
  })

  it("ouro use refuses missing credentials unless forced", async () => {
    emitTestEvent("provider cli use missing credentials")
    const bundlesRoot = makeTempDir("provider-cli-missing-bundles")
    const homeDir = makeTempDir("provider-cli-missing-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeProviderCredentialPool(homeDir, credentialPool({ providers: {} }))

    const result = await runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("no credentials")
    expect(result).toContain("ouro auth --agent Slugger --provider minimax")
    expect(mockPingProvider).not.toHaveBeenCalled()
    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.lanes.inner.provider).toBe("anthropic")
  })

  it("ouro use treats unavailable agent vault credentials as unavailable credentials", async () => {
    emitTestEvent("provider cli use invalid credential pool")
    const bundlesRoot = makeTempDir("provider-cli-invalid-pool-bundles")
    const homeDir = makeTempDir("provider-cli-invalid-pool-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeUnavailableProviderCredentialPool("Slugger", "vault locked")

    const result = await runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("no credentials")
    expect(result).toContain("ouro auth --agent Slugger --provider minimax")
  })

  it("ouro use treats invalid agent vault credential records as unavailable credentials", async () => {
    emitTestEvent("provider cli use invalid credential record")
    const bundlesRoot = makeTempDir("provider-cli-invalid-record-bundles")
    const homeDir = makeTempDir("provider-cli-invalid-record-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeInvalidProviderCredentialPool("Slugger", "bad vault payload")

    const result = await runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("no credentials")
    expect(result).toContain("ouro auth --agent Slugger --provider minimax")
  })

  it("ouro use treats a missing vault credential record as missing credentials", async () => {
    emitTestEvent("provider cli use missing credential record")
    const bundlesRoot = makeTempDir("provider-cli-missing-record-bundles")
    const homeDir = makeTempDir("provider-cli-missing-record-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeMissingProviderCredentialPool("Slugger")

    const result = await runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("no credentials")
    expect(result).toContain("ouro auth --agent Slugger --provider minimax")
  })

  it("ouro use keeps progress visible when the credential read throws", async () => {
    emitTestEvent("provider cli use credential read throws")
    const bundlesRoot = makeTempDir("provider-cli-use-read-throws-bundles")
    const homeDir = makeTempDir("provider-cli-use-read-throws-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    mockProviderCredentials.refreshProviderCredentialPool.mockRejectedValueOnce(new Error("vault exploded"))
    const deps = makeCliDeps(homeDir, bundlesRoot)

    await expect(runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
    ], deps)).rejects.toThrow("vault exploded")

    const output = (deps as OuroCliDeps & { _output: string[] })._output.join("\n")
    expect(output).toContain("... reading minimax credentials")
  })

  it("ouro use --force records a failed binding when credentials are unavailable", async () => {
    emitTestEvent("provider cli use force missing credentials")
    const bundlesRoot = makeTempDir("provider-cli-force-missing-bundles")
    const homeDir = makeTempDir("provider-cli-force-missing-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeProviderCredentialPool(homeDir, credentialPool({ providers: {} }))

    const result = await runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
      "--force",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("forced")
    expect(result).toContain("no credentials")
    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.lanes.inner).toMatchObject({
      provider: "minimax",
      model: "MiniMax-M2.5",
      source: "agent.json",
    })
  })

  it("ouro use refuses failed live checks unless forced", async () => {
    emitTestEvent("provider cli use failed check without force")
    const bundlesRoot = makeTempDir("provider-cli-failed-check-bundles")
    const homeDir = makeTempDir("provider-cli-failed-check-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockResolvedValue({ ok: false, message: "bad key", attempts: 3 })

    const result = await runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("failed (bad key)")
    expect(result).toContain("--force")
    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.lanes.inner.provider).toBe("anthropic")
  })

  it("ouro check records readiness for Sentinel repair commands", async () => {
    emitTestEvent("provider cli check records sentinel readiness")
    const bundlesRoot = makeTempDir("provider-cli-check-readiness-bundles")
    const homeDir = makeTempDir("provider-cli-check-readiness-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockResolvedValue({ ok: true, message: "ok", attempts: [1, 2] })

    const exactRepairCommand = ["check", "--agent", "Slugger", "--lane", "outward"]
    expect(parseOuroCommand(exactRepairCommand)).toEqual({
      kind: "provider.check",
      agent: "Slugger",
      lane: "outward",
    })

    const result = await runOuroCli(exactRepairCommand, makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("Slugger outward anthropic / claude-opus-4-6: ready")
    expect(readProviderLaneReadiness({
      agentName: "Slugger",
      lane: "outward",
      provider: "anthropic",
      model: "claude-opus-4-6",
      credentialRevision: "cred_anthropic_1",
    })).toMatchObject({
      status: "ready",
      checkedAt: expect.any(String),
      attempts: 2,
    })
    clearProviderReadinessCache()
    expect(readProviderLaneReadiness({
      agentName: "Slugger",
      lane: "outward",
      provider: "anthropic",
      model: "claude-opus-4-6",
      credentialRevision: "cred_anthropic_1",
      agentRoot: agentRoot(bundlesRoot, "Slugger"),
    })).toMatchObject({
      status: "ready",
      checkedAt: expect.any(String),
      attempts: 2,
    })
    const visibility = buildAgentProviderVisibility({
      agentName: "Slugger",
      agentRoot: agentRoot(bundlesRoot, "Slugger"),
      homeDir,
    })
    expect(visibility.lanes.find((lane) => lane.lane === "outward")).toMatchObject({
      readiness: { status: "ready", attempts: 2 },
    })
  })

  it.each(["outward", "inner"] as const)("ouro check keeps only an answering backup in %s status", async (lane) => {
    const bundlesRoot = makeTempDir("provider-cli-backup-bundles")
    const homeDir = makeTempDir("provider-cli-backup-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const root = agentRoot(bundlesRoot, "Slugger")
    const configPath = path.join(root, "agent.json")
    const config = JSON.parse(fs.readFileSync(configPath, "utf8"))
    const backup = { provider: "minimax", model: "MiniMax-M2.5" }
    config.providerFallback = [backup]
    fs.writeFileSync(configPath, JSON.stringify(config))
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockImplementation(async (provider) => provider === "minimax"
      ? { ok: true }
      : { ok: false, classification: "auth-failure", message: "401 invalid x-api-key" })

    await runOuroCli(["check", "--agent", "Slugger", "--lane", lane], makeCliDeps(homeDir, bundlesRoot))
    clearProviderReadinessCache()
    const visibility = buildAgentProviderVisibility({ agentName: "Slugger", agentRoot: root, homeDir })
    expect(visibility.lanes.find((entry) => entry.lane === lane)?.readiness).toMatchObject({
      status: "failed", error: "401 invalid x-api-key", backup,
    })
    const other = lane === "outward" ? "inner" : "outward"
    expect(visibility.lanes.find((entry) => entry.lane === other)?.readiness.status).toBe("unknown")
    const status = await runOuroCli(["status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(status).toContain("failed: 401 invalid x-api-key; answering on the backup minimax / MiniMax-M2.5")
    const providers = providerVisibilityStatusRows(visibility)
    const json = await runOuroCli(["status", "--json"], makeCliDeps(homeDir, bundlesRoot, {
      sendCommand: async () => ({ ok: true, data: { overview: {}, workers: [], senses: [], sync: [], agents: [], providers } }),
    }))
    expect(JSON.parse(json).providers.find((entry: { lane: string }) => entry.lane === lane)).toMatchObject({
      readiness: "failed", detail: "401 invalid x-api-key; answering on the backup minimax / MiniMax-M2.5",
    })

    mockPingProvider.mockResolvedValue({ ok: false, classification: "auth-failure", message: "401 unavailable" })
    await runOuroCli(["check", "--agent", "Slugger", "--lane", lane], makeCliDeps(homeDir, bundlesRoot))
    clearProviderReadinessCache()
    const failed = buildAgentProviderVisibility({ agentName: "Slugger", agentRoot: root, homeDir })
    expect(failed.lanes.find((entry) => entry.lane === lane)?.readiness.backup).toBeUndefined()
    expect(failed.lanes.find((entry) => entry.lane === lane)?.readiness.status).toBe("failed")
    expect(await runOuroCli(["status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))).not.toContain("answering on the backup")
  })

  it("ouro use --force records the broken binding without durable readiness state", async () => {
    emitTestEvent("provider cli use force failed readiness")
    const bundlesRoot = makeTempDir("provider-cli-force-bundles")
    const homeDir = makeTempDir("provider-cli-force-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockResolvedValue({ ok: false, message: "bad key", attempts: 3 })

    const result = await runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "MiniMax-M2.5",
      "--force",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("forced")
    expect(result).toContain("bad key")
    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.lanes.inner).toMatchObject({
      provider: "minimax",
      model: "MiniMax-M2.5",
      source: "agent.json",
    })
  })

  it("ouro use rejects clearly incompatible provider/model pairs even with force", async () => {
    emitTestEvent("provider cli use incompatible force")
    const bundlesRoot = makeTempDir("provider-cli-use-incompatible-force-bundles")
    const homeDir = makeTempDir("provider-cli-use-incompatible-force-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeProviderCredentialPool(homeDir, credentialPool())

    const result = await runOuroCli([
      "use",
      "--agent",
      "Slugger",
      "--lane",
      "inner",
      "--provider",
      "minimax",
      "--model",
      "gpt-5.5",
      "--force",
    ], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("MiniMax is currently paired with gpt-5.5")
    expect(result).toContain("ouro use --agent Slugger --lane inner --provider minimax --model MiniMax-M3")
    expect(mockPingProvider).not.toHaveBeenCalledWith("minimax", expect.anything(), expect.anything())
    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.lanes.inner).toMatchObject({
      provider: "anthropic",
      model: "claude-opus-4-6",
    })
  })

  it("ouro auth delegates storage to the auth flow and does not switch bindings", async () => {
    emitTestEvent("provider cli auth delegates storage")
    const bundlesRoot = makeTempDir("provider-cli-auth-bundles")
    const homeDir = makeTempDir("provider-cli-auth-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      runAuthFlow: async (input) => {
        input.onProgress?.("starting minimax credential entry...")
        input.onProgress?.("storing minimax credentials in Slugger's vault...")
        return {
          agentName: "Slugger",
          provider: "minimax",
          message: "authenticated Slugger with minimax",
          credentialPath: "providers/minimax",
          credentials: { apiKey: "new-minimax-secret" },
        }
      },
    })
    const result = await runOuroCli([
      "auth",
      "--agent",
      "Slugger",
      "--provider",
      "minimax",
    ], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("authenticated Slugger with minimax")
    expect(output).toContain("... authenticating minimax")
    expect(output).toContain("starting minimax credential entry")
    expect(output).toContain("storing minimax credentials")
    expect(output).toContain("✓ authenticating minimax")
    expect(output).toContain("... verifying minimax")
    expect(output).toContain("✓ verifying minimax")
    expect(output).not.toContain("new-minimax-secret")
    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.lanes.inner.provider).toBe("anthropic")
    expect(stateResult.state.lanes.outward.provider).toBe("anthropic")
  })

  it("ouro auth lands on a shared completion board in TTY mode", async () => {
    emitTestEvent("provider cli auth tty board")
    const bundlesRoot = makeTempDir("provider-cli-auth-tty-bundles")
    const homeDir = makeTempDir("provider-cli-auth-tty-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeProviderCredentialPool(homeDir, credentialPool())

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      isTTY: true,
      stdoutColumns: 78,
      runAuthFlow: async (input) => {
        input.onProgress?.("starting minimax credential entry...")
        input.onProgress?.("storing minimax credentials in Slugger's vault...")
        return {
          agentName: "Slugger",
          provider: "minimax",
          message: "authenticated Slugger with minimax",
          credentialPath: "providers/minimax",
          credentials: { apiKey: "new-minimax-secret" },
        }
      },
    })

    const result = await runOuroCli([
      "auth",
      "--agent",
      "Slugger",
      "--provider",
      "minimax",
    ], deps)

    expect(result).toContain("Provider auth")
    expect(result).toContain("Slugger can now use minimax when this lane is selected.")
    expect(result).toContain("What changed")
    expect(result).toContain("Next moves")
    expect(result).toContain("secret was not printed")
  })

  it("vault unlock stores local unlock material and probes the agent vault", async () => {
    emitTestEvent("provider cli vault unlock")
    const bundlesRoot = makeTempDir("provider-cli-vault-unlock-bundles")
    const homeDir = makeTempDir("provider-cli-vault-unlock-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "unlock-material",
    })
    mockVaultDeps.probeCredentialVaultAccess.mockImplementationOnce(async (_agent: string, _secret: string, options?: { onProgress?: (detail: string) => void }) => {
      options?.onProgress?.("signing in to https://vault.ouro.bot as slugger@ouro.bot")
    })
    const result = await runOuroCli([
      "vault",
      "unlock",
      "--agent",
      "Slugger",
      "--store",
      "plaintext-file",
    ], deps)
    const output = (deps as OuroCliDeps & { _output: string[] })._output.join("")

    expect(result).toContain("vault unlocked for Slugger")
    expect(result).toContain("explicit plaintext fallback")
    expect(output).toContain("... checking vault access")
    expect(output).toContain("✓ checking vault access")
    expect(output).toContain("... saving local unlock")
    expect(output).toContain("✓ saving local unlock")
    expect(output.indexOf("... checking vault access")).toBeLessThan(output.indexOf("... saving local unlock"))
    expect(output).toContain("signing in to https://vault.ouro.bot as slugger@ouro.bot")
    expect(mockVaultDeps.probeCredentialVaultAccess).toHaveBeenCalledWith(
      "Slugger",
      "unlock-material",
      { homeDir, onProgress: expect.any(Function) },
    )
    expect(mockVaultDeps.storeVaultUnlockSecret).toHaveBeenCalledWith(
      { agentName: "Slugger", email: "slugger@ouro.bot", serverUrl: "https://vault.ouro.bot" },
      "unlock-material",
      { homeDir, store: "plaintext-file" },
    )
    expect(mockVaultDeps.resetCredentialStore).toHaveBeenCalled()

    mockVaultDeps.storeVaultUnlockSecret.mockReturnValueOnce({ kind: "macos-keychain", secure: true, location: "macOS Keychain" })
    const secureResult = await runOuroCli([
      "vault",
      "unlock",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "unlock-material",
    }))
    expect(secureResult).toContain("local unlock store: macos-keychain")
    expect(secureResult).not.toContain("explicit plaintext fallback")

    mockVaultDeps.storeVaultUnlockSecret.mockReturnValueOnce({ kind: "sealed-file", secure: false, location: "sealed" })
    const sealedResult = await runOuroCli(["vault", "unlock", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, { promptSecret: async () => "unlock-material" }))
    expect(sealedResult).toContain("local unlock store: sealed-file (encrypted to this machine and user)")
  })

  it("vault unlock does not overwrite local unlock material when the candidate secret fails validation", async () => {
    emitTestEvent("provider cli vault unlock validates before storing")
    const bundlesRoot = makeTempDir("provider-cli-vault-unlock-validate-bundles")
    const homeDir = makeTempDir("provider-cli-vault-unlock-validate-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    mockVaultDeps.probeCredentialVaultAccess.mockRejectedValueOnce(new Error("bw CLI rejected the saved vault unlock secret"))

    await expect(runOuroCli([
      "vault",
      "unlock",
      "--agent",
      "Slugger",
      "--store",
      "plaintext-file",
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "wrong-unlock-material",
    }))).rejects.toThrow("bw CLI rejected the saved vault unlock secret")

    expect(mockVaultDeps.probeCredentialVaultAccess).toHaveBeenCalledWith(
      "Slugger",
      "wrong-unlock-material",
      { homeDir, onProgress: expect.any(Function) },
    )
    expect(mockVaultDeps.storeVaultUnlockSecret).not.toHaveBeenCalled()
  })

  it("vault unlock rejects SerpentGuide and non-interactive runs", async () => {
    emitTestEvent("provider cli vault unlock guards")
    const bundlesRoot = makeTempDir("provider-cli-vault-unlock-guards-bundles")
    const homeDir = makeTempDir("provider-cli-vault-unlock-guards-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli(["vault", "unlock", "--agent", "SerpentGuide"], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "unlock-material",
    }))).rejects.toThrow("SerpentGuide does not have a persistent credential vault")
    await expect(runOuroCli(["vault", "unlock", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot)))
      .rejects.toThrow("vault unlock requires an interactive secret prompt")
    // The code its Ouro AX card names, so an agent knows to hand the step to the person.
    await expect(runOuroCli(["vault", "unlock", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot)))
      .rejects.toMatchObject({ code: "needs-terminal" })
  })

  it("vault create writes vault locator, stores unlock material, and handles existing accounts", async () => {
    emitTestEvent("provider cli vault create")
    const bundlesRoot = makeTempDir("provider-cli-vault-create-bundles")
    const homeDir = makeTempDir("provider-cli-vault-create-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const createDeps = makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "Chosen-create-secret1!",
    })
    const created = await runOuroCli([
      "vault",
      "create",
      "--agent",
      "Slugger",
      "--email",
      "operator@example.com",
      "--server",
      "https://vault.example.com",
      "--store",
      "plaintext-file",
    ], createDeps)
    const createOutput = (createDeps as OuroCliDeps & { _output: string[] })._output.join("")

    expect(created).toContain("vault created for Slugger")
    expect(created).not.toContain("vault unlock secret:")
    expect(createOutput).toContain("... creating vault account")
    expect(createOutput).toContain("✓ creating vault account")
    expect(createOutput).toContain("... saving local unlock")
    expect(createOutput).toContain("✓ saving local unlock")
    expect(createOutput).toContain("... checking vault access")
    expect(createOutput).toContain("✓ checking vault access")
    expect(mockVaultDeps.createVaultAccount).toHaveBeenCalledWith(
      "Ouro credential vault",
      "https://vault.example.com",
      "operator@example.com",
      "Chosen-create-secret1!",
    )
    expect(readAgentConfig(bundlesRoot, "Slugger").vault).toEqual({
      email: "operator@example.com",
      serverUrl: "https://vault.example.com",
    })

    mockVaultDeps.createVaultAccount.mockResolvedValueOnce({ success: false, error: "already exists" })
    mockVaultDeps.storeVaultUnlockSecret.mockClear()
    const failedDeps = makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "Chosen-create-secret1!",
    })
    const configBeforeFailure = fs.readFileSync(path.join(bundlesRoot, "Slugger.ouro", "agent.json"), "utf8")
    await expect(runOuroCli([
      "vault",
      "create",
      "--agent",
      "Slugger",
      "--email",
      "operator@example.com",
      "--server",
      "https://vault.example.com",
    ], failedDeps)).rejects.toThrow("vault create failed for Slugger: already exists\n\nIf this vault account already exists, run:\n  ouro vault unlock --agent Slugger")
    const failedOutput = (failedDeps as OuroCliDeps & { _output: string[] })._output.join("")
    expect(failedOutput).toContain("✗ creating vault account")
    expect(failedOutput).not.toContain("✓ creating vault account")
    expect(mockVaultDeps.storeVaultUnlockSecret).not.toHaveBeenCalled()
    expect(fs.readFileSync(path.join(bundlesRoot, "Slugger.ouro", "agent.json"), "utf8")).toBe(configBeforeFailure)

    mockVaultDeps.createVaultAccount.mockRejectedValueOnce(new Error("network down"))
    const rejectedDeps = makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "Chosen-create-secret1!",
    })
    await expect(runOuroCli([
      "vault",
      "create",
      "--agent",
      "Slugger",
      "--email",
      "operator@example.com",
      "--server",
      "https://vault.example.com",
    ], rejectedDeps)).rejects.toThrow("network down")
    const rejectedOutput = (rejectedDeps as OuroCliDeps & { _output: string[] })._output.join("")
    expect(rejectedOutput).toContain("... creating vault account")
    expect(rejectedOutput).toContain("✗ creating vault account")
    expect(rejectedOutput).toContain("failed")
  })

  it("vault create fails before creating an account when this machine has no unlock store", async () => {
    emitTestEvent("provider cli vault create no unlock store")
    const bundlesRoot = makeTempDir("provider-cli-vault-create-nostore-bundles")
    const homeDir = makeTempDir("provider-cli-vault-create-nostore-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    mockVaultDeps.resolveVaultUnlockStore.mockImplementationOnce(() => {
      throw new Error("No supported secure local secret store was found on this machine for Slugger.")
    })
    const promptSecret = vi.fn(async () => "Chosen-create-secret1!")

    await expect(runOuroCli([
      "vault",
      "create",
      "--agent",
      "Slugger",
      "--email",
      "operator@example.com",
      "--server",
      "https://vault.example.com",
    ], makeCliDeps(homeDir, bundlesRoot, { promptSecret }))).rejects.toThrow("No supported secure local secret store")

    expect(mockVaultDeps.resolveVaultUnlockStore).toHaveBeenCalledWith(
      { agentName: "Slugger", email: "operator@example.com", serverUrl: "https://vault.example.com" },
      { homeDir, store: undefined },
    )
    expect(promptSecret).not.toHaveBeenCalled()
    expect(mockVaultDeps.createVaultAccount).not.toHaveBeenCalled()
  })

  it("vault create points to vault unlock when only saving the unlock secret failed", async () => {
    emitTestEvent("provider cli vault create refused keychain")
    const bundlesRoot = makeTempDir("provider-cli-vault-create-refused-bundles")
    const homeDir = makeTempDir("provider-cli-vault-create-refused-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    mockVaultDeps.storeVaultUnlockSecret.mockImplementationOnce(() => {
      throw Object.assign(new Error("the keychain said no"), { code: "keychain-refused" })
    })

    const failed = runOuroCli(["vault", "create", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "Chosen-vault-secret1!",
    }))

    await expect(failed).rejects.toMatchObject({
      code: "keychain-refused",
      message: "The vault was created, but its unlock secret was not saved on this computer. Next, run `ouro vault unlock --agent Slugger` with the secret you just chose, not this command again. the keychain said no",
    })
    expect(mockVaultDeps.createVaultAccount).toHaveBeenCalledTimes(1)
  })

  it("vault unlock keeps the code its card names and drops a file error's", async () => {
    emitTestEvent("provider cli vault unlock refused keychain")
    const bundlesRoot = makeTempDir("provider-cli-vault-unlock-refused-bundles")
    const homeDir = makeTempDir("provider-cli-vault-unlock-refused-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    for (const [code, kept] of [["keychain-refused", "keychain-refused"], ["EACCES", undefined]]) {
      mockVaultDeps.storeVaultUnlockSecret.mockImplementationOnce(() => {
        throw Object.assign(new Error("not saved"), { code })
      })
      const failed = await runOuroCli(["vault", "unlock", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
        promptSecret: async () => "Chosen-vault-secret1!",
      })).catch((error: unknown) => error)
      expect(failed).toMatchObject({ message: "not saved" })
      expect((failed as { code?: string }).code).toBe(kept)
    }
  })

  it("vault create defaults to the stable agent email when no locator exists", async () => {
    emitTestEvent("provider cli vault create stable default")
	    const bundlesRoot = makeTempDir("provider-cli-vault-create-default-bundles")
	    const homeDir = makeTempDir("provider-cli-vault-create-default-home")
	    writeAgentConfig(bundlesRoot, "Slugger")
	    const promptQuestions: string[] = []

	    const result = await runOuroCli([
	      "vault",
	      "create",
	      "--agent",
	      "Slugger",
	    ], makeCliDeps(homeDir, bundlesRoot, {
	      promptSecret: async (question) => {
	        promptQuestions.push(question)
	        return "Chosen-vault-secret1!"
	      },
	    }))

	    expect(result).toContain("vault created for Slugger")
	    expect(result).toContain("vault: slugger@ouro.bot at https://vault.ouro.bot")
	    expect(promptQuestions).toEqual([
	      "Choose Slugger's Ouro vault unlock secret (slugger@ouro.bot): ",
	      "Confirm Slugger's Ouro vault unlock secret (slugger@ouro.bot): ",
	    ])
	    expect(mockVaultDeps.createVaultAccount).toHaveBeenCalledWith(
      "Ouro credential vault",
      "https://vault.ouro.bot",
      "slugger@ouro.bot",
      "Chosen-vault-secret1!",
    )
  })

  it("runs bundle sync after vault create mutates a sync-enabled bundle", async () => {
    emitTestEvent("provider cli vault create bundle sync")
    const bundlesRoot = makeTempDir("provider-cli-vault-create-sync-bundles")
    const homeDir = makeTempDir("provider-cli-vault-create-sync-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.sync = { enabled: true }
    })
    const root = agentRoot(bundlesRoot, "Slugger")
    initBundleGit(root)

    const result = await runOuroCli([
      "vault",
      "create",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "Chosen-vault-secret1!",
    }))

    expect(result).toContain("vault created for Slugger")
    expect(result).toContain("bundle sync: ran post-change sync (remote: origin)")
    expect(execFileSync("git", ["status", "--porcelain"], { cwd: root, stdio: "pipe" }).toString().trim()).toBe("")
    expect(execFileSync("git", ["log", "--oneline", "-1"], { cwd: root, stdio: "pipe" }).toString()).toContain("sync: update")
  })

  it("ouro repair guides locked-vault repair with typed choices", async () => {
    emitTestEvent("provider cli repair locked vault")
    const bundlesRoot = makeTempDir("provider-cli-repair-vault-bundles")
    const homeDir = makeTempDir("provider-cli-repair-vault-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentVaultLocator(bundlesRoot, "Slugger", {
      email: "slugger@ouro.bot",
      serverUrl: "https://vault.ouro.bot",
    })
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeUnavailableProviderCredentialPool("Slugger", "vault locked")

    const prompts: string[] = []
    const result = await runOuroCli(["repair", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (prompt) => {
        prompts.push(prompt)
        return "1"
      },
      promptSecret: async (question) => {
        expect(question).toBe("Slugger's Ouro vault unlock secret (slugger@ouro.bot): ")
        return "saved-unlock-secret"
      },
    }))

    expect(result).toContain("repair step finished for Slugger.")
    expect(result).toContain("Slugger: vault locked")
    expect(result).toContain("1. Unlock with saved secret")
    expect(result).toContain("   ouro vault unlock --agent Slugger")
    expect(prompts).toContain("Choose [1-4]: ")
    expect(mockVaultDeps.storeVaultUnlockSecret).toHaveBeenCalledWith(
      { agentName: "Slugger", email: "slugger@ouro.bot", serverUrl: "https://vault.ouro.bot" },
      "saved-unlock-secret",
      { homeDir, store: undefined },
    )
  })

  it("ouro repair renders a shared readiness board in TTY mode before prompting", async () => {
    emitTestEvent("provider cli repair shared board")
    const bundlesRoot = makeTempDir("provider-cli-repair-board-bundles")
    const homeDir = makeTempDir("provider-cli-repair-board-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentVaultLocator(bundlesRoot, "Slugger", {
      email: "slugger@ouro.bot",
      serverUrl: "https://vault.ouro.bot",
    })
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeUnavailableProviderCredentialPool("Slugger", "vault locked")

    const prompts: string[] = []
    const result = await runOuroCli(["repair", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      isTTY: true,
      stdoutColumns: 74,
      promptInput: async (prompt) => {
        prompts.push(prompt)
        return "4"
      },
    }))

    expect(result).toContain("___    _   _")
    expect(result).toContain("Repair Slugger")
    expect(result).toContain("Unlock with saved secret")
    expect(result).toContain("[human required]")
    expect(prompts).toContain("Choose [1-4]: ")
  })

  it("ouro repair explains when no agents are available", async () => {
    emitTestEvent("provider cli repair no agents")
    const bundlesRoot = makeTempDir("provider-cli-repair-empty-bundles")
    const homeDir = makeTempDir("provider-cli-repair-empty-home")

    const result = await runOuroCli(["repair"], makeCliDeps(homeDir, bundlesRoot, {
      listDiscoveredAgents: () => [],
    }))

    expect(result).toBe("no agents found to repair.")
  })

  it("ouro repair reports ready agents without prompting", async () => {
    emitTestEvent("provider cli repair ready agent")
    const bundlesRoot = makeTempDir("provider-cli-repair-ready-bundles")
    const homeDir = makeTempDir("provider-cli-repair-ready-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockResolvedValue({ ok: true, message: "ok", attempts: 1 })
    const promptInput = vi.fn(async () => "1")

    const result = await runOuroCli(["repair", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput,
    }))

    expect(result).toContain("Slugger: ready")
    expect(promptInput).not.toHaveBeenCalled()
  })

  it("ouro repair offers vault creation when an existing agent has no vault locator yet", async () => {
    emitTestEvent("provider cli repair missing vault locator")
    const bundlesRoot = makeTempDir("provider-cli-repair-create-bundles")
    const homeDir = makeTempDir("provider-cli-repair-create-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeUnavailableProviderCredentialPool(
      "Slugger",
      "credential vault is not configured in /tmp/Slugger.ouro/agent.json. Run 'ouro vault create --agent Slugger' to create this agent's vault before loading or storing credentials.",
    )

	    const prompts: string[] = []
	    const secretPrompts: string[] = []
	    const result = await runOuroCli(["repair", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
	      promptInput: async (prompt) => {
	        prompts.push(prompt)
	        return "1"
	      },
	      promptSecret: async (question) => {
	        secretPrompts.push(question)
	        return "Chosen-vault-secret1!"
	      },
	    }))

    expect(result).toContain("Slugger: vault not configured")
    expect(result).toContain("1. Create this agent's vault")
    expect(result).toContain("   ouro vault create --agent Slugger")
	    expect(result).toContain("repair step finished for Slugger.")
	    expect(prompts).toContain("Choose [1-3]: ")
	    expect(secretPrompts).toEqual([
	      "Choose Slugger's Ouro vault unlock secret (slugger@ouro.bot): ",
	      "Confirm Slugger's Ouro vault unlock secret (slugger@ouro.bot): ",
	    ])
	    expect(mockVaultDeps.createVaultAccount).toHaveBeenCalledWith(
      "Ouro credential vault",
      "https://vault.ouro.bot",
      "slugger@ouro.bot",
      "Chosen-vault-secret1!",
    )
  })

  it.each([
    "bw CLI error: bw CLI rejected the saved vault unlock secret for this machine",
    "The vault rejected the unlock secret saved on this machine for Old Agent (bw CLI rejected the saved vault unlock secret for this machine). The saved secret was kept. If the vault's unlock secret changed, run `ouro vault unlock --agent Old Agent` once with the current secret.",
  ])("ouro repair explains a rejected unlock without repeating an unusable command: %s", async (rejection) => {
    const bundlesRoot = makeTempDir("repair-rejection")
    const homeDir = makeTempDir("repair-home")
    writeAgentConfig(bundlesRoot, "Old Agent")
    writeUnavailableProviderCredentialPool("Old Agent", rejection)
    const setExitCode = vi.fn()
    const result = await runOuroCli(["repair", "--agent", "Old Agent"], makeCliDeps(homeDir, bundlesRoot, { setExitCode }))

    expect(result).toContain("rejected")
    expect(result).toContain("ouro vault unlock --agent 'Old Agent'")
    expect(result).toMatch(/empty replacement vault[\s\S]*ouro vault replace --agent 'Old Agent'/)
    expect(result).not.toContain("--agent Old Agent")
    expect(setExitCode).toHaveBeenCalledWith(3)
  })

  it.each([false, { provider: "anthropic" }])("ouro repair quotes the agent in the fix for privateRuntime %j", async (privateRuntime) => {
    const bundlesRoot = makeTempDir("repair-private-runtime")
    const homeDir = makeTempDir("repair-home")
    writeAgentConfig(bundlesRoot, "Old Agent")
    updateAgentConfig(bundlesRoot, "Old Agent", (config) => { config.privateRuntime = privateRuntime })
    const result = await runOuroCli(["repair", "--agent", "Old Agent"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("privateRuntime")
    expect(result).toContain("ouro use --agent 'Old Agent' --lane inner")
  })

  it("ouro repair refuses a name that isn't here instead of suggesting to hatch it", async () => {
    emitTestEvent("provider cli repair missing agent")
    const bundlesRoot = makeTempDir("provider-cli-repair-missing-bundles")
    const homeDir = makeTempDir("provider-cli-repair-missing-home")

    await expect(runOuroCli(["repair", "--agent", "Missing"], makeCliDeps(homeDir, bundlesRoot))).rejects.toMatchObject({ code: "no-agent" })
  })

  it("ouro repair can replace a locked vault from the typed repair menu", async () => {
    emitTestEvent("provider cli repair vault replace")
    const bundlesRoot = makeTempDir("provider-cli-repair-replace-bundles")
    const homeDir = makeTempDir("provider-cli-repair-replace-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentVaultLocator(bundlesRoot, "Slugger", {
      email: "slugger@ouro.bot",
      serverUrl: "https://vault.ouro.bot",
    })
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    writeUnavailableProviderCredentialPool("Slugger", "vault locked")

	    const result = await runOuroCli(["repair", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
	      promptInput: async () => "2",
	      promptSecret: async () => "Chosen-replacement-material1!",
	    }))

    expect(result).toContain("vault replaced for Slugger")
    expect(result).toContain("repair step finished for Slugger.")
  })

  it("ouro repair can refresh provider credentials from the typed repair menu", async () => {
    emitTestEvent("provider cli repair provider auth")
    const bundlesRoot = makeTempDir("provider-cli-repair-auth-bundles")
    const homeDir = makeTempDir("provider-cli-repair-auth-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection())
    mockProviderCredentials.refreshProviderCredentialPool
      .mockResolvedValueOnce({
        ok: false,
        reason: "missing",
        poolPath: "vault:Slugger:providers/*",
        error: "provider credentials have not been loaded from vault",
      })
      .mockResolvedValueOnce(okCredentialPool("Slugger", credentialPool()))
    mockProviderCredentials.pools.set(
      "Slugger",
      okCredentialPool("Slugger", credentialPool()),
    )
    const runAuthFlow = vi.fn(async (input: { onProgress?: (message: string) => void }) => {
      input.onProgress?.("starting anthropic credential entry...")
      return { ok: true, message: "authenticated Slugger with anthropic" }
    })

    const result = await runOuroCli(["repair", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => "1",
      runAuthFlow,
    }))

    expect(runAuthFlow).toHaveBeenCalledWith({
      agentName: "Slugger",
      provider: "anthropic",
      promptInput: expect.any(Function),
      onProgress: expect.any(Function),
    })
    expect(result).toContain("... authenticating anthropic")
    expect(result).toContain("starting anthropic credential entry...")
    expect(result).toContain("✓ authenticating anthropic")
    expect(result).toContain("... verifying anthropic")
    expect(result).toContain("✓ verifying anthropic")
    expect(result).toContain("authenticated Slugger with anthropic")
    expect(result).toContain("refreshed in-memory provider credentials for Slugger")
    expect(result).toContain("repair step finished for Slugger.")
  })

  it("ouro repair uses the default auth flow when no test runner is injected", async () => {
    emitTestEvent("provider cli repair default provider auth")
    const bundlesRoot = makeTempDir("provider-cli-repair-default-auth-bundles")
    const homeDir = makeTempDir("provider-cli-repair-default-auth-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
    }))
    writeMissingProviderCredentialPool("Slugger")
    const prompts: string[] = []

    const result = await runOuroCli(["repair", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return question.startsWith("Choose ") ? "1" : "minimax-secret"
      },
    }))

    expect(prompts).toContain("Choose [1-3]: ")
    expect(prompts).toContain("MiniMax API key: ")
    expect(mockVaultDeps.rawSecrets.get("Slugger:providers/minimax")).toContain("minimax-secret")
    expect(result).toContain("checking Slugger's vault access...")
    expect(result).toContain("opening Slugger's vault session...")
    expect(result).toContain("storing minimax credentials in Slugger's vault...")
    expect(result).toContain("refreshing in-memory provider credential pool from Slugger's vault...")
    expect(result).toContain("credentials stored at providers/minimax; in-memory provider credential pool refreshed.")
    expect(result).toContain("authenticated Slugger with minimax")
    expect(result).toContain("repair step finished for Slugger.")
  })

  it("vault create can use an explicit email and prompted unlock material", async () => {
    emitTestEvent("provider cli vault create prompts")
    const bundlesRoot = makeTempDir("provider-cli-vault-create-prompt-bundles")
    const homeDir = makeTempDir("provider-cli-vault-create-prompt-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const prompts: string[] = []
    mockVaultDeps.storeVaultUnlockSecret.mockReturnValueOnce({ kind: "macos-keychain", secure: true, location: "macOS Keychain" })

    const result = await runOuroCli(["vault", "create", "--agent", "Slugger", "--email", "operator@example.com"], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async (question) => {
        prompts.push(`secret:${question}`)
        return "Chosen-unlock-material1!"
      },
    }))

    expect(result).toContain("vault created for Slugger")
    expect(result).not.toContain("vault unlock secret:")
    expect(result).toContain("local unlock store: macos-keychain")
	    expect(result).not.toContain("explicit plaintext fallback")
	    expect(prompts).toEqual([
	      "secret:Choose Slugger's Ouro vault unlock secret (operator@example.com): ",
	      "secret:Confirm Slugger's Ouro vault unlock secret (operator@example.com): ",
	    ])
    expect(mockVaultDeps.createVaultAccount).toHaveBeenCalledWith(
      "Ouro credential vault",
      "https://vault.ouro.bot",
      "operator@example.com",
      "Chosen-unlock-material1!",
    )
  })

  it("vault create and unlock read the unlock secret from --secret-file without a prompt", async () => {
    emitTestEvent("provider cli vault secret file")
    const bundlesRoot = makeTempDir("provider-cli-vault-secret-file-bundles")
    const homeDir = makeTempDir("provider-cli-vault-secret-file-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const secretFile = path.join(homeDir, "unlock-secret")
    fs.writeFileSync(secretFile, "Chosen-unlock-material1!\n", { mode: 0o600 })
    mockVaultDeps.storeVaultUnlockSecret.mockReturnValueOnce({ kind: "plaintext-file", secure: false, location: secretFile })

    const created = await runOuroCli(["vault", "create", "--agent", "Slugger", "--email", "operator@example.com", "--secret-file", secretFile], makeCliDeps(homeDir, bundlesRoot))
    expect(created).toContain("vault created for Slugger")
    expect(mockVaultDeps.createVaultAccount).toHaveBeenCalledWith("Ouro credential vault", "https://vault.ouro.bot", "operator@example.com", "Chosen-unlock-material1!")

    await runOuroCli(["vault", "unlock", "--agent", "Slugger", "--secret-file", secretFile], makeCliDeps(homeDir, bundlesRoot))
    expect(mockVaultDeps.probeCredentialVaultAccess).toHaveBeenLastCalledWith("Slugger", "Chosen-unlock-material1!", { homeDir, onProgress: expect.any(Function) })

    fs.writeFileSync(secretFile, "weak\n")
    await expect(runOuroCli(["vault", "create", "--agent", "Slugger", "--secret-file", secretFile], makeCliDeps(homeDir, bundlesRoot)))
      .rejects.toThrow("vault unlock secret is too weak")
    fs.writeFileSync(secretFile, "\n")
    await expect(runOuroCli(["vault", "unlock", "--agent", "Slugger", "--secret-file", secretFile], makeCliDeps(homeDir, bundlesRoot)))
      .rejects.toThrow(`--secret-file ${secretFile} is empty.`)
  })

  it("vault replace creates an empty vault at the stable agent email by default", async () => {
    emitTestEvent("provider cli vault replace")
	    const bundlesRoot = makeTempDir("provider-cli-vault-replace-bundles")
	    const homeDir = makeTempDir("provider-cli-vault-replace-home")
	    writeAgentConfig(bundlesRoot, "Slugger")
	    const promptQuestions: string[] = []

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptSecret: async (question) => {
        promptQuestions.push(question)
        return "Chosen-replacement-secret1!"
      },
    })
    const result = await runOuroCli([
      "vault",
      "replace",
      "--agent",
      "Slugger",
      "--server",
      "https://vault.example.com",
      "--store",
      "plaintext-file",
	    ], deps)
    const output = (deps as OuroCliDeps & { _output: string[] })._output.join("")

    expect(result).toContain("vault replaced for Slugger")
    expect(output).toContain("... creating vault account")
    expect(output).toContain("✓ creating vault account")
    expect(output).toContain("... saving local unlock")
    expect(output).toContain("✓ saving local unlock")
    expect(output).toContain("... checking vault access")
    expect(output).toContain("✓ checking vault access")
    expect(result).toContain("vault: slugger@ouro.bot at https://vault.example.com")
    expect(result).toContain("imported: none")
    expect(result).toContain("next: ouro repair --agent Slugger")
	    expect(result).toContain("Keep the vault unlock secret saved outside Ouro")
	    expect(result).not.toContain("Chosen-replacement-secret1!")
	    expect(promptQuestions).toEqual([
	      "Choose a new value for Slugger's Ouro vault unlock secret (slugger@ouro.bot): ",
	      "Confirm the new value for Slugger's Ouro vault unlock secret (slugger@ouro.bot): ",
	    ])
	    expect(mockVaultDeps.createVaultAccount).toHaveBeenCalledWith(
      "Ouro credential vault",
      "https://vault.example.com",
      "slugger@ouro.bot",
      "Chosen-replacement-secret1!",
    )
    expect(mockVaultDeps.storeVaultUnlockSecret).toHaveBeenCalledWith(
      { agentName: "Slugger", email: "slugger@ouro.bot", serverUrl: "https://vault.example.com" },
      "Chosen-replacement-secret1!",
      { homeDir, store: "plaintext-file" },
    )
    expect(readAgentConfig(bundlesRoot, "Slugger").vault).toEqual({
      email: "slugger@ouro.bot",
      serverUrl: "https://vault.example.com",
    })
    expect(mockVaultDeps.rawSecrets.size).toBe(0)
  })

  it("vault replace lands on a shared TTY repair board instead of a raw transcript", async () => {
    emitTestEvent("provider cli vault replace tty board")
    const bundlesRoot = makeTempDir("provider-cli-vault-replace-tty-bundles")
    const homeDir = makeTempDir("provider-cli-vault-replace-tty-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const result = await runOuroCli([
      "vault",
      "replace",
      "--agent",
      "Slugger",
      "--server",
      "https://vault.example.com",
    ], makeCliDeps(homeDir, bundlesRoot, {
      isTTY: true,
      stdoutColumns: 78,
      promptSecret: async () => "Chosen-replacement-secret1!",
    }))

    expect(result).toContain("Credential vault")
    expect(result).toContain("Slugger now has a fresh empty vault.")
    expect(result).toContain("What changed")
    expect(result).toContain("Next moves")
    expect(result).toContain("secret was not printed")
  })

  it("vault replace reports bundle sync when the repaired bundle is sync-enabled", async () => {
    emitTestEvent("provider cli vault replace bundle sync")
    const bundlesRoot = makeTempDir("provider-cli-vault-replace-sync-bundles")
    const homeDir = makeTempDir("provider-cli-vault-replace-sync-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.sync = { enabled: true }
    })
    initBundleGit(agentRoot(bundlesRoot, "Slugger"))

    const result = await runOuroCli([
      "vault",
      "replace",
      "--agent",
      "Slugger",
      "--server",
      "https://vault.example.com",
    ], makeCliDeps(homeDir, bundlesRoot, {
      isTTY: true,
      stdoutColumns: 78,
      promptSecret: async () => "Chosen-replacement-secret1!",
    }))

    expect(result).toContain("bundle sync: ran post-change sync (remote: origin)")
    expect(execFileSync("git", ["log", "--oneline", "-1"], {
      cwd: agentRoot(bundlesRoot, "Slugger"),
      stdio: "pipe",
    }).toString()).toContain("sync: update")
  })

  it("vault replace repairs prior generated replacement emails instead of compounding them", async () => {
    emitTestEvent("provider cli vault replace stable default")
    const bundlesRoot = makeTempDir("provider-cli-vault-replace-stable-bundles")
    const homeDir = makeTempDir("provider-cli-vault-replace-stable-home")
    writeAgentConfig(bundlesRoot, "Slugger")
	    writeAgentVaultLocator(bundlesRoot, "Slugger", {
	      email: "slugger+replaced-20260412201000+replaced-20260415233600@ouro.bot",
	      serverUrl: "https://vault.example.com",
	    })
	    const promptQuestions: string[] = []

    const result = await runOuroCli([
      "vault",
      "replace",
      "--agent",
      "Slugger",
	    ], makeCliDeps(homeDir, bundlesRoot, {
	      now: () => Date.parse(NOW),
	      promptSecret: async (question) => {
	        promptQuestions.push(question)
	        return "Chosen-replacement-secret1!"
	      },
	    }))

	    expect(result).toContain("vault: slugger@ouro.bot at https://vault.example.com")
	    expect(promptQuestions).toEqual([
	      "Choose a new value for Slugger's Ouro vault unlock secret (slugger@ouro.bot): ",
	      "Confirm the new value for Slugger's Ouro vault unlock secret (slugger@ouro.bot): ",
	    ])
	    expect(result).not.toContain("+replaced-20260412201000")
    expect(result).not.toContain("+replaced-20260415233600")
    expect(mockVaultDeps.createVaultAccount).toHaveBeenCalledWith(
      "Ouro credential vault",
      "https://vault.example.com",
      "slugger@ouro.bot",
      "Chosen-replacement-secret1!",
    )
  })

  it("vault replace covers prompted secrets, failures, and guards", async () => {
    emitTestEvent("provider cli vault replace guards")
    const bundlesRoot = makeTempDir("provider-cli-vault-replace-guards-bundles")
    const homeDir = makeTempDir("provider-cli-vault-replace-guards-home")
	    writeAgentConfig(bundlesRoot, "Slugger")
	    const promptQuestions: string[] = []
	    mockVaultDeps.storeVaultUnlockSecret.mockReturnValueOnce({
      kind: "macos-keychain",
      secure: true,
      location: "macOS Keychain",
    })

    const prompted = await runOuroCli([
      "vault",
      "replace",
      "--agent",
      "Slugger",
      "--email",
      "slugger+manual@example.com",
	    ], makeCliDeps(homeDir, bundlesRoot, {
	      promptSecret: async (question) => {
	        promptQuestions.push(question)
	        return "Chosen-replacement-secret1!"
	      },
	    }))
    expect(prompted).toContain("vault replaced for Slugger")
	    expect(prompted).toContain("local unlock store: macos-keychain")
	    expect(prompted).not.toContain("explicit plaintext fallback")
	    expect(prompted).not.toContain("Chosen-replacement-secret1!")
	    expect(promptQuestions).toEqual([
	      "Choose a new value for Slugger's Ouro vault unlock secret (slugger+manual@example.com): ",
	      "Confirm the new value for Slugger's Ouro vault unlock secret (slugger+manual@example.com): ",
	    ])

    await expect(runOuroCli([
      "vault",
      "replace",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot))).rejects.toThrow("vault replace requires an interactive secret prompt")
    await expect(runOuroCli([
      "vault",
      "replace",
      "--agent",
      "Slugger",
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "   ",
    }))).rejects.toThrow("vault replace requires an unlock secret")
    await expect(runOuroCli(["vault", "replace", "--agent", "SerpentGuide"], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "Chosen-replacement-secret1!",
    }))).rejects.toThrow("Replace the hatchling agent vault")
    await expect(runOuroCli([
      "vault",
      "replace",
      "--agent",
      "Slugger",
      "--generate-unlock-secret",
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "Chosen-replacement-secret1!",
    }))).rejects.toThrow("vault replace no longer supports --generate-unlock-secret")

    mockVaultDeps.createVaultAccount.mockResolvedValueOnce({ success: false, error: "already exists" })
    const failed = await runOuroCli([
      "vault",
      "replace",
      "--agent",
      "Slugger",
      "--email",
      "slugger+manual@example.com",
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "Chosen-replacement-secret1!",
    }))
    expect(failed).toContain("vault replace failed for Slugger: already exists")
    expect(failed).toContain("If this is the existing vault, run:")
    expect(failed).toContain("ouro vault unlock --agent Slugger")
    expect(failed).toContain("If the unlock secret is lost and you intentionally need a different vault account, rerun with --email <email>.")
  })

  it("vault recover creates a replacement vault and imports local JSON credential exports without printing values", async () => {
    emitTestEvent("provider cli vault recover")
    const bundlesRoot = makeTempDir("provider-cli-vault-recover-bundles")
    const homeDir = makeTempDir("provider-cli-vault-recover-home")
    const sourceDir = makeTempDir("provider-cli-vault-recover-source")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeMachineIdentity(homeDir, "machine_recover")
    const legacySecretsPath = path.join(sourceDir, "legacy-secrets.json")
    const providerPoolPath = path.join(sourceDir, "provider-pool.json")
    fs.writeFileSync(legacySecretsPath, JSON.stringify({
      providers: {
        minimax: { apiKey: "mini-secret", model: "MiniMax-M2.5" },
        "github-copilot": { githubToken: "gh-secret", baseUrl: "https://api.githubcopilot.com" },
	      },
	      bluebubbles: { serverUrl: "http://bluebubbles.local", password: "bb-secret" },
	      operatorNote: "scalar-secret",
	      vault: { masterPassword: "" },
	    }), "utf-8")
    fs.writeFileSync(providerPoolPath, JSON.stringify({
      schemaVersion: 1,
      updatedAt: NOW,
      providers: {
	        anthropic: {
	          provider: "anthropic",
	          credentials: { setupToken: "anthropic-secret", expiresAt: 1_777_777_777, ignoredFlag: true },
	          config: null,
	        },
      },
      bluebubbles: { accountId: "default" },
    }), "utf-8")

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptSecret: async () => "Chosen-recovery-secret1!",
    })
    const result = await runOuroCli([
      "vault",
      "recover",
      "--agent",
      "Slugger",
      "--from",
      legacySecretsPath,
      "--from",
      providerPoolPath,
      "--server",
      "https://vault.example.com",
      "--store",
      "plaintext-file",
    ], deps)
    const output = (deps as OuroCliDeps & { _output: string[] })._output.join("")

    expect(result).toContain("vault recovered for Slugger")
    expect(output).toContain("... creating vault account")
    expect(output).toContain("✓ creating vault account")
    expect(output).toContain("... saving local unlock")
    expect(output).toContain("✓ saving local unlock")
    expect(output).toContain("... checking vault access")
    expect(output).toContain("✓ checking vault access")
    expect(output).toContain("... importing recovered credentials")
    expect(output).toContain("✓ importing recovered credentials")
    expect(result).toContain("vault: slugger@ouro.bot at https://vault.example.com")
    expect(result).toContain("provider credentials imported: anthropic, github-copilot, minimax")
    expect(result).toContain("runtime credentials imported: operatorNote")
    expect(result).toContain("machine runtime credentials imported: bluebubbles.accountId, bluebubbles.password, bluebubbles.serverUrl")
    expect(result).toContain("credential values were not printed")
    expect(result).not.toContain("mini-secret")
    expect(result).not.toContain("gh-secret")
	    expect(result).not.toContain("anthropic-secret")
	    expect(result).not.toContain("bb-secret")
	    expect(result).not.toContain("scalar-secret")
    expect(mockVaultDeps.createVaultAccount).toHaveBeenCalledWith(
      "Ouro credential vault",
      "https://vault.example.com",
      "slugger@ouro.bot",
      "Chosen-recovery-secret1!",
    )
    expect(mockVaultDeps.storeVaultUnlockSecret).toHaveBeenCalledWith(
      { agentName: "Slugger", email: "slugger@ouro.bot", serverUrl: "https://vault.example.com" },
      "Chosen-recovery-secret1!",
      { homeDir, store: "plaintext-file" },
    )
    expect(readAgentConfig(bundlesRoot, "Slugger").vault).toEqual({
      email: "slugger@ouro.bot",
      serverUrl: "https://vault.example.com",
    })
    const minimaxRaw = mockVaultDeps.rawSecrets.get("Slugger:providers/minimax")
    expect(minimaxRaw).toBeDefined()
    expect(JSON.parse(minimaxRaw ?? "{}")).toMatchObject({
      kind: "provider-credential",
      provider: "minimax",
      credentials: { apiKey: "mini-secret" },
      config: {},
    })
	    const githubRaw = mockVaultDeps.rawSecrets.get("Slugger:providers/github-copilot")
	    expect(JSON.parse(githubRaw ?? "{}")).toMatchObject({
	      provider: "github-copilot",
	      credentials: { githubToken: "gh-secret" },
	      config: { baseUrl: "https://api.githubcopilot.com" },
	    })
	    const anthropicRaw = mockVaultDeps.rawSecrets.get("Slugger:providers/anthropic")
	    expect(JSON.parse(anthropicRaw ?? "{}")).toMatchObject({
	      provider: "anthropic",
	      credentials: { setupToken: "anthropic-secret", expiresAt: 1_777_777_777 },
	    })
    const runtimeRaw = mockVaultDeps.rawSecrets.get("Slugger:runtime/config")
    expect(runtimeRaw).toBeDefined()
    const runtime = JSON.parse(runtimeRaw ?? "{}") as { config: Record<string, unknown> }
    expect(runtime.config).toEqual({
      operatorNote: "scalar-secret",
    })
    const machineRuntimeRaw = mockVaultDeps.rawSecrets.get("Slugger:runtime/machines/machine_recover/config")
    expect(machineRuntimeRaw).toBeDefined()
    const machineRuntime = JSON.parse(machineRuntimeRaw ?? "{}") as { config: Record<string, unknown> }
    expect(machineRuntime.config).toEqual({
      bluebubbles: { serverUrl: "http://bluebubbles.local", password: "bb-secret", accountId: "default" },
    })
    expect(runtime.config).not.toHaveProperty("providers")
    expect(runtime.config).not.toHaveProperty("vault")
  })

  it("vault recover reports bundle sync when the recovered bundle is sync-enabled", async () => {
    emitTestEvent("provider cli vault recover bundle sync")
    const bundlesRoot = makeTempDir("provider-cli-vault-recover-sync-bundles")
    const homeDir = makeTempDir("provider-cli-vault-recover-sync-home")
    const sourceDir = makeTempDir("provider-cli-vault-recover-sync-source")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.sync = { enabled: true }
    })
    initBundleGit(agentRoot(bundlesRoot, "Slugger"))
    writeMachineIdentity(homeDir, "machine_recover_sync")

    const legacySecretsPath = path.join(sourceDir, "legacy-secrets.json")
    fs.writeFileSync(legacySecretsPath, JSON.stringify({
      providers: {
        minimax: { apiKey: "mini-secret", model: "MiniMax-M2.5" },
      },
      vault: { masterPassword: "" },
    }), "utf-8")

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptSecret: async () => "Chosen-recovery-secret1!",
    })
    const result = await runOuroCli([
      "vault",
      "recover",
      "--agent",
      "Slugger",
      "--from",
      legacySecretsPath,
      "--server",
      "https://vault.example.com",
      "--store",
      "plaintext-file",
    ], deps)

    expect(result).toContain("bundle sync: ran post-change sync (remote: origin)")
    expect(execFileSync("git", ["log", "--oneline", "-1"], {
      cwd: agentRoot(bundlesRoot, "Slugger"),
      stdio: "pipe",
    }).toString()).toContain("sync: update")
  })

	  it("vault recover covers empty imports, prompted secrets, failures, and guards", async () => {
	    emitTestEvent("provider cli vault recover guards")
	    const bundlesRoot = makeTempDir("provider-cli-vault-recover-guards-bundles")
	    const homeDir = makeTempDir("provider-cli-vault-recover-guards-home")
	    const sourceDir = makeTempDir("provider-cli-vault-recover-guards-source")
    writeAgentConfig(bundlesRoot, "Slugger")
    const emptySource = path.join(sourceDir, "empty.json")
	    fs.writeFileSync(emptySource, JSON.stringify({
	      providers: {
	        minimax: { credentials: null, config: null },
	        anthropic: null,
	        "not-a-provider": { apiKey: "ignored-secret" },
	      },
		    }), "utf-8")
	    const promptQuestions: string[] = []

	    const prompted = await runOuroCli([
      "vault",
      "recover",
      "--agent",
      "Slugger",
      "--from",
      emptySource,
      "--email",
      "slugger+manual@example.com",
	    ], makeCliDeps(homeDir, bundlesRoot, {
	      promptSecret: async (question) => {
	        promptQuestions.push(question)
	        return "Chosen-recovery-secret1!"
	      },
	    }))
    expect(prompted).toContain("provider credentials imported: none")
    expect(prompted).toContain("runtime credentials imported: none")
    expect(prompted).toContain("machine runtime credentials imported: none")
	    expect(prompted).toContain("Keep the vault unlock secret saved outside Ouro")
	    expect(prompted).not.toContain("Chosen-recovery-secret1!")
	    expect(prompted).not.toContain("ignored-secret")
	    expect(promptQuestions).toEqual([
	      "Choose a new value for Slugger's Ouro vault unlock secret (slugger+manual@example.com): ",
	      "Confirm the new value for Slugger's Ouro vault unlock secret (slugger+manual@example.com): ",
	    ])

    await expect(runOuroCli([
      "vault",
      "recover",
      "--agent",
      "Slugger",
      "--from",
      emptySource,
    ], makeCliDeps(homeDir, bundlesRoot))).rejects.toThrow("vault recover requires an interactive secret prompt")
    await expect(runOuroCli([
      "vault",
      "recover",
      "--agent",
      "Slugger",
      "--from",
      emptySource,
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "   ",
    }))).rejects.toThrow("vault recover requires an unlock secret")

    await expect(runOuroCli([
      "vault",
      "recover",
      "--agent",
      "SerpentGuide",
      "--from",
      emptySource,
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "Chosen-recovery-secret1!",
    }))).rejects.toThrow("Recover the hatchling agent vault")

    mockVaultDeps.createVaultAccount.mockResolvedValueOnce({ success: false, error: "already exists" })
    const failed = await runOuroCli([
      "vault",
      "recover",
      "--agent",
      "Slugger",
      "--from",
      emptySource,
      "--email",
      "slugger+manual@example.com",
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "Chosen-recovery-secret1!",
    }))
    expect(failed).toContain("vault recover failed for Slugger: already exists")
    expect(failed).toContain("If this is the existing vault, run:")
    expect(failed).toContain("ouro vault unlock --agent Slugger")
    expect(failed).toContain("If the unlock secret is lost and you intentionally need a different vault account, rerun with --email <email>.")

    const nonObjectSource = path.join(sourceDir, "non-object.json")
    fs.writeFileSync(nonObjectSource, "[]", "utf-8")
    const nonObjectPromptSecret = vi.fn(async () => "unused-recovery-secret")
    await expect(runOuroCli([
      "vault",
      "recover",
      "--agent",
      "Slugger",
      "--from",
      nonObjectSource,
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: nonObjectPromptSecret,
    }))).rejects.toThrow("must be a JSON object")
    expect(nonObjectPromptSecret).not.toHaveBeenCalled()

    const missingPromptSecret = vi.fn(async () => "unused-recovery-secret")
    await expect(runOuroCli([
      "vault",
      "recover",
      "--agent",
      "Slugger",
      "--from",
      path.join(sourceDir, "missing.json"),
	    ], makeCliDeps(homeDir, bundlesRoot, {
	      promptSecret: missingPromptSecret,
	    }))).rejects.toThrow("cannot read vault recover source")
    expect(missingPromptSecret).not.toHaveBeenCalled()
	  })

	  it("vault recover explains sanitized defaults and secure local stores", async () => {
	    emitTestEvent("provider cli vault recover edge cases")
	    const bundlesRoot = makeTempDir("provider-cli-vault-recover-edge-bundles")
	    const homeDir = makeTempDir("provider-cli-vault-recover-edge-home")
	    const sourceDir = makeTempDir("provider-cli-vault-recover-edge-source")
	    writeAgentConfig(bundlesRoot, "!!!")
	    const emptySource = path.join(sourceDir, "empty.json")
	    fs.writeFileSync(emptySource, JSON.stringify({ providers: {} }), "utf-8")
	    mockVaultDeps.storeVaultUnlockSecret.mockReturnValueOnce({
	      kind: "macos-keychain",
	      secure: true,
	      location: "macOS Keychain",
	    })

	    const recovered = await runOuroCli([
	      "vault",
	      "recover",
	      "--agent",
	      "!!!",
	      "--from",
	      emptySource,
	    ], makeCliDeps(homeDir, bundlesRoot, {
	      now: () => Date.parse(NOW),
	      promptSecret: async () => "Chosen-recovery-secret1!",
	    }))

	    expect(recovered).toContain("vault: agent@ouro.bot at https://vault.ouro.bot")
	    expect(recovered).toContain("local unlock store: macos-keychain")
	    expect(recovered).not.toContain("explicit plaintext fallback")

	    writeAgentConfig(bundlesRoot, "TopLevel")
	    const topLevelProviderSource = path.join(sourceDir, "top-level-provider.json")
	    fs.writeFileSync(topLevelProviderSource, JSON.stringify({
	      minimax: { apiKey: "top-level-mini-secret" },
	    }), "utf-8")

	    const topLevelRecovered = await runOuroCli([
	      "vault",
	      "recover",
	      "--agent",
	      "TopLevel",
	      "--from",
	      topLevelProviderSource,
	    ], makeCliDeps(homeDir, bundlesRoot, {
	      now: () => Date.parse(NOW),
	      promptSecret: async () => "Chosen-recovery-secret1!",
	    }))

	    expect(topLevelRecovered).toContain("provider credentials imported: minimax")
	    expect(topLevelRecovered).toContain("runtime credentials imported: none")
	    expect(topLevelRecovered).not.toContain("top-level-mini-secret")
	  })

	  it("vault create rejects unsupported persistent SerpentGuide vaults and missing inputs", async () => {
    emitTestEvent("provider cli vault create guards")
    const bundlesRoot = makeTempDir("provider-cli-vault-create-guards-bundles")
    const homeDir = makeTempDir("provider-cli-vault-create-guards-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli(["vault", "create", "--agent", "SerpentGuide"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => "operator@example.com",
      promptSecret: async () => "Chosen-create-secret1!",
    }))).rejects.toThrow("Create a vault for the hatchling agent")
    await expect(runOuroCli(["vault", "create", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot)))
      .rejects.toThrow("vault create requires an interactive secret prompt")
    await expect(runOuroCli(["vault", "create", "--agent", "Slugger", "--email", "operator@example.com"], makeCliDeps(homeDir, bundlesRoot)))
      .rejects.toThrow("vault create requires an interactive secret prompt")
    await expect(runOuroCli(["vault", "create", "--agent", "Slugger", "--email", "operator@example.com"], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "   ",
    }))).rejects.toThrow("vault create requires an unlock secret")
    await expect(runOuroCli([
      "vault",
      "create",
      "--agent",
      "Slugger",
      "--email",
      "operator@example.com",
      "--generate-unlock-secret",
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "unused",
    }))).rejects.toThrow("no longer supports --generate-unlock-secret")
    await expect(runOuroCli([
      "vault",
      "recover",
      "--agent",
      "Slugger",
      "--from",
      path.join(homeDir, "missing.json"),
      "--generate-unlock-secret",
    ], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "unused",
    }))).rejects.toThrow("no longer supports --generate-unlock-secret")
  })

  it("vault status reports local unlock state and vault provider summaries", async () => {
    emitTestEvent("provider cli vault status")
    const bundlesRoot = makeTempDir("provider-cli-vault-status-bundles")
    const homeDir = makeTempDir("provider-cli-vault-status-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentVaultLocator(bundlesRoot, "Slugger", {
      email: "slugger@example.com",
      serverUrl: "https://vault.example.com",
    })
    mockVaultDeps.getVaultUnlockStatus.mockReturnValueOnce({
      configured: true,
      stored: true,
      store: { kind: "plaintext-file", secure: false, location: "/tmp/ouro-unlock" },
      fix: "available",
    })
    writeProviderCredentialPool(homeDir, credentialPool())
    writeRuntimeConfig("Slugger", {
      bluebubbles: { password: "bb-secret" },
      integrations: { perplexityApiKey: "pplx-secret" },
    })

    const deps = makeCliDeps(homeDir, bundlesRoot)
    const result = await runOuroCli(["vault", "status", "--agent", "Slugger"], deps)
    const output = (deps as OuroCliDeps & { _output: string[] })._output.join("")

    expect(result).toContain("agent: Slugger")
    expect(output).toContain("... reading runtime credentials")
    expect(output).toContain("✓ reading runtime credentials")
    expect(output).toContain("... reading provider credentials")
    expect(output).toContain("✓ reading provider credentials")
    expect(result).toContain("local unlock: available")
    expect(result).toContain("runtime credentials: bluebubbles.password, integrations.perplexityApiKey")
    expect(result).not.toContain("bb-secret")
    expect(result).not.toContain("pplx-secret")
    expect(result).toContain("minimax: credential fields apiKey")
    expect(result).toContain("anthropic: credential fields setupToken")

    mockVaultDeps.getVaultUnlockStatus.mockReturnValueOnce({
      configured: true,
      stored: true,
      store: { kind: "macos-keychain", secure: true, location: "macOS Keychain" },
      fix: "available",
    })
    writeProviderCredentialPool(homeDir, credentialPool({ providers: {} }))
    const empty = await runOuroCli(["vault", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(empty).toContain("local unlock store: macos-keychain")
    expect(empty).toContain("provider credentials: none stored")

    mockVaultDeps.getVaultUnlockStatus.mockReturnValueOnce({
      configured: true,
      stored: true,
      store: { kind: "macos-keychain", secure: true, location: "macOS Keychain" },
      fix: "available",
    })
    writeProviderCredentialPool(homeDir, credentialPool({
      providers: {
        minimax: {
          provider: "minimax",
          revision: "cred_empty",
          updatedAt: NOW,
          credentials: {},
          config: {},
          provenance: { source: "manual", updatedAt: NOW },
        },
      },
    }))
    const noneFields = await runOuroCli(["vault", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(noneFields).toContain("minimax: credential fields none, config fields none")

    mockVaultDeps.getVaultUnlockStatus.mockReturnValueOnce({
      configured: true,
      stored: true,
      store: { kind: "macos-keychain", secure: true, location: "macOS Keychain" },
      fix: "available",
    })
    mockVaultDeps.rawSecrets.delete("Slugger:runtime/config")
    resetRuntimeCredentialConfigCache()
    writeProviderCredentialPool(homeDir, credentialPool({ providers: {} }))
    const missingRuntime = await runOuroCli(["vault", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(missingRuntime).toContain("runtime credentials: missing")
    expect(missingRuntime).toContain("ouro vault config set --agent Slugger")

    mockVaultDeps.getVaultUnlockStatus.mockReturnValueOnce({
      configured: true,
      stored: true,
      store: { kind: "macos-keychain", secure: true, location: "macOS Keychain" },
      fix: "available",
    })
    writeRuntimeConfig("Slugger", {})
    resetRuntimeCredentialConfigCache()
    writeProviderCredentialPool(homeDir, credentialPool({ providers: {} }))
    const emptyRuntime = await runOuroCli(["vault", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(emptyRuntime).toContain("vault locator: agent.json")
    expect(emptyRuntime).toContain("vault: slugger@example.com at https://vault.example.com")
    expect(emptyRuntime).toContain("runtime credentials: none stored")

    mockVaultDeps.getVaultUnlockStatus.mockReturnValueOnce({
      configured: true,
      stored: true,
      store: { kind: "macos-keychain", secure: true, location: "macOS Keychain" },
      fix: "available",
    })
    mockVaultDeps.rawSecrets.set("Slugger:runtime/config", JSON.stringify({
      schemaVersion: 1,
      kind: "wrong",
      updatedAt: NOW,
      config: {},
    }))
    resetRuntimeCredentialConfigCache()
    writeProviderCredentialPool(homeDir, credentialPool({ providers: {} }))
    const invalidRuntime = await runOuroCli(["vault", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(invalidRuntime).toContain("runtime credentials: invalid")
    expect(invalidRuntime).not.toContain("store sense/integration credentials")

    mockVaultDeps.getVaultUnlockStatus.mockReturnValueOnce({
      configured: true,
      stored: true,
      store: { kind: "macos-keychain", secure: true, location: "macOS Keychain" },
      fix: "available",
    })
    writeUnavailableProviderCredentialPool("Slugger", "vault locked")
    const unavailable = await runOuroCli(["vault", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(unavailable).toContain("provider credentials: unavailable (vault locked)")

    mockVaultDeps.getVaultUnlockStatus.mockReturnValueOnce({
      configured: true,
      stored: false,
      store: { kind: "plaintext-file", secure: false, location: "/tmp/ouro-unlock" },
      fix: "run ouro vault unlock",
    })
    const missing = await runOuroCli(["vault", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(missing).toContain("local unlock: missing")
    expect(missing).toContain("run ouro vault unlock")

    mockVaultDeps.getVaultUnlockStatus.mockReturnValueOnce({
      configured: false,
      stored: false,
      fix: "no local store",
    })
    const noStore = await runOuroCli(["vault", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(noStore).toContain("local unlock store: unavailable")

    const serpent = await runOuroCli(["vault", "status", "--agent", "SerpentGuide"], makeCliDeps(homeDir, bundlesRoot))
    expect(serpent).toContain("SerpentGuide has no persistent credential vault")
  })

  it("vault status gives a create path when an existing agent has no vault locator", async () => {
    emitTestEvent("provider cli vault status no locator")
    const bundlesRoot = makeTempDir("provider-cli-vault-status-no-locator-bundles")
    const homeDir = makeTempDir("provider-cli-vault-status-no-locator-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const result = await runOuroCli(["vault", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("vault locator: not configured in agent.json")
    expect(result).toContain("local unlock: not checked")
    expect(result).toContain("ouro vault create --agent Slugger")
    expect(result).toContain("ouro auth --agent Slugger --provider <provider>")
    expect(mockVaultDeps.getVaultUnlockStatus).not.toHaveBeenCalled()
  })

  it("vault commands don't send an agent on ouro-v2 to runtime credentials it never reads", async () => {
    emitTestEvent("provider cli vault runtime credentials on v2")
    const bundlesRoot = makeTempDir("provider-cli-vault-v2-bundles")
    const homeDir = makeTempDir("provider-cli-vault-v2-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    fs.writeFileSync(path.join(bundlesRoot, "Slugger.ouro", "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
    const run = (...args: string[]) => runOuroCli(["vault", ...args, "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      isTTY: true,
      promptSecret: async () => "Chosen-replacement-secret1!",
    }))

    const noVault = await run("status")
    expect(noVault).toContain("ouro auth --agent Slugger --provider <provider>")
    expect(noVault).not.toContain("ouro provider refresh")

    const replaced = await run("replace", "--server", "https://vault.example.com")
    expect(replaced).toContain("Re-enter provider credentials")
    expect(replaced.replace(/[^\w']+/g, " ")).toContain("Only ouro's mail account rsvp and a2a identity commands need them")
    const words = (text: string) => text.replace(/[^\w'-]+/g, " ")
    expect(words(replaced)).toContain("ouro up --agent Slugger")
    writeJson(path.join(bundlesRoot, "Slugger.ouro", "state", "daemon.json"), { pid: process.pid })
    expect(words(await run("replace", "--server", "https://vault.example.com"))).toContain("ouro restart --agent Slugger")

    mockVaultDeps.rawSecrets.clear()
    resetRuntimeCredentialConfigCache()
    mockVaultDeps.getVaultUnlockStatus.mockReturnValueOnce({
      configured: true,
      stored: true,
      store: { kind: "macos-keychain", secure: true, location: "macOS Keychain" },
      fix: "available",
    })
    const status = await run("status")
    expect(status).toContain("runtime credentials: none stored (only ouro's mail, account, rsvp and a2a identity commands need them)")
    expect(status).not.toContain("ouro vault config set")

    const empty = await run("config", "status", "--scope", "all")
    expect(empty.match(/status: none stored/g)).toHaveLength(2)
    expect(empty).not.toContain("fix:")
    expect(empty.match(/ouro-v2 and its senses don't read this/g)).toHaveLength(1)

    const set = await run("config", "set", "--key", "voice.twilioAuthToken", "--value", "super-secret")
    expect(set).toContain("stored voice.twilioAuthToken for Slugger")
    expect(set).toContain("ouro-v2 and its senses don't read this; ouro's mail, account, rsvp and a2a identity commands do")
    expect(set).toContain("v1-to-v2-cutover.md#phase-3-starting-the-v2-daemon--native-senses")
    expect(set).not.toContain("super-secret")
    expect(mockVaultDeps.rawSecrets.get("Slugger:runtime/config")).toContain("super-secret")
  })

  it("keeps machine-scoped set and status on the undated v2 machine ID", async () => {
    emitTestEvent("provider cli machine identity compatibility")
    const bundlesRoot = makeTempDir("machine-id-bundles")
    const homeDir = makeTempDir("machine-id-home")
    writeAgentConfig(bundlesRoot, "helper")
    const file = path.join(homeDir, ".ouro-cli", "machine.json")
    writeJson(file, { schemaVersion: 1, machineId: "machine_original", hostnameAliases: ["unit-host"] })
    const deps = makeCliDeps(homeDir, bundlesRoot, { now: () => Date.parse(NOW) })
    const scope = ["--agent", "helper", "--scope", "machine"]
    const hostname = vi.mocked(os.hostname).mockReturnValue("unit-host")
    try {
      const set = await runOuroCli(["vault", "config", "set", ...scope, "--key", "bluebubbles.serverUrl", "--value", "https://example.invalid"], deps)
      expect(set).toContain("item: vault:helper:runtime/machines/machine_original/config")
      expect([...mockVaultDeps.rawSecrets.keys()]).toEqual(["helper:runtime/machines/machine_original/config"])
      resetRuntimeCredentialConfigCache()
      const status = await runOuroCli(["vault", "config", "status", ...scope], deps)
      expect(status).toContain("machine runtime config item: vault:helper:runtime/machines/machine_original/config")
      expect(status).toContain("fields: bluebubbles.serverUrl")
      expect(JSON.parse(fs.readFileSync(file, "utf8")).machineId).toBe("machine_original")
    } finally {
      hostname.mockReset()
    }
  })

  it("vault config set and status manage runtime credentials without printing values", async () => {
    emitTestEvent("provider cli vault config")
    const bundlesRoot = makeTempDir("provider-cli-vault-config-bundles")
    const homeDir = makeTempDir("provider-cli-vault-config-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeRuntimeConfig("Slugger", {
      bluebubbles: { serverUrl: "http://localhost:1234" },
    })

    const deps = makeCliDeps(homeDir, bundlesRoot, { now: () => Date.parse(NOW) })
    const set = await runOuroCli(
      ["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles.password", "--value", "super-secret"],
      deps,
    )

    expect(set).toContain("stored bluebubbles.password for Slugger")
    expect(set).toContain("value was not printed")
    expect(set).not.toContain("super-secret")
    const raw = mockVaultDeps.rawSecrets.get("Slugger:runtime/config")
    expect(raw).toBeDefined()
    const stored = JSON.parse(raw ?? "{}") as { config: { bluebubbles?: { serverUrl?: string; password?: string } } }
    expect(stored.config.bluebubbles?.serverUrl).toBe("http://localhost:1234")
    expect(stored.config.bluebubbles?.password).toBe("super-secret")

    const outputAfterSet = (deps as OuroCliDeps & { _output: string[] })._output.join("")
    expect(outputAfterSet).toContain("... storing runtime credential")
    expect(outputAfterSet).toContain("✓ storing runtime credential")

    const statusDeps = makeCliDeps(homeDir, bundlesRoot)
    const status = await runOuroCli(["vault", "config", "status", "--agent", "Slugger"], statusDeps)
    const statusOutput = (statusDeps as OuroCliDeps & { _output: string[] })._output.join("")
    expect(status).toContain("runtime config item: vault:Slugger:runtime/config")
    expect(status).toContain("fields: bluebubbles.password, bluebubbles.serverUrl")
    expect(status).not.toContain("super-secret")
    expect(statusOutput).toContain("... reading agent runtime config")
    expect(statusOutput).toContain("✓ reading agent runtime config")

    writeRuntimeConfig("Slugger", {})
    resetRuntimeCredentialConfigCache()
    const emptyStatus = await runOuroCli(["vault", "config", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(emptyStatus).toContain("fields: none stored")

    mockVaultDeps.rawSecrets.set("Slugger:runtime/config", JSON.stringify({
      schemaVersion: 1,
      kind: "wrong",
      updatedAt: NOW,
      config: {},
    }))
    resetRuntimeCredentialConfigCache()
    const invalidStatus = await runOuroCli(["vault", "config", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(invalidStatus).toContain("status: invalid")
    expect(invalidStatus).toContain("ouro vault unlock --agent Slugger")

    mockVaultDeps.rawSecrets.clear()
    resetRuntimeCredentialConfigCache()
    const allScopesMissing = await runOuroCli(["vault", "config", "status", "--agent", "Slugger", "--scope", "all"], makeCliDeps(homeDir, bundlesRoot))
    expect(allScopesMissing).toContain("agent runtime config item: vault:Slugger:runtime/config")
    expect(allScopesMissing).toContain("machine runtime config item: vault:Slugger:runtime/machines/")
    expect(allScopesMissing).toContain("ouro vault config set --agent Slugger --key <field> --scope machine")

    writeMachineIdentity(homeDir, "machine_config")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/machines/machine_config/config", runtimeConfigSecret({
      bluebubbles: { serverUrl: "http://127.0.0.1:1234" },
      a2a: { identity: { ed25519Seed: "keep-a2a-seed" } },
      voice: {
        whisperCliPath: "/opt/homebrew/bin/whisper-cli",
        whisperModelPath: "/models/ggml-base.en.bin",
      },
    }))
    resetRuntimeCredentialConfigCache()
    const machineSet = await runOuroCli(
      ["vault", "config", "set", "--agent", "Slugger", "--scope", "machine", "--key", "bluebubbles.password", "--value", "local-password"],
      makeCliDeps(homeDir, bundlesRoot, { now: () => Date.parse(NOW) }),
    )
    expect(machineSet).toContain("stored bluebubbles.password for Slugger")
    expect(machineSet).toContain("this machine's vault runtime config item")
    expect(machineSet).not.toContain("local-password")
    const machineStored = readRuntimeSecret("Slugger", "runtime/machines/machine_config/config")
    expect(machineStored.config).toMatchObject({
      bluebubbles: {
        serverUrl: "http://127.0.0.1:1234",
        password: "local-password",
      },
      a2a: { identity: { ed25519Seed: "keep-a2a-seed" } },
      voice: {
        whisperCliPath: "/opt/homebrew/bin/whisper-cli",
        whisperModelPath: "/models/ggml-base.en.bin",
      },
    })

    // A secret piped through --value-file is stored trimmed and never echoed, and never touched argv.
    const valueFile = path.join(homeDir, "unraid-read-key")
    fs.writeFileSync(valueFile, "file-held-key\n")
    resetRuntimeCredentialConfigCache()
    // A bare key is only for an agent whose product reads it.
    writeAgentConfig(bundlesRoot, "helper")
    const setForHelper = (key: string) => runOuroCli(
      ["vault", "config", "set", "--agent", "helper", "--scope", "machine", "--key", key, "--value-file", valueFile],
      makeCliDeps(homeDir, bundlesRoot, { now: () => Date.parse(NOW) }),
    )
    await setForHelper("bluebubbles.password")
    await expect(setForHelper("unraidReadApiKey")).rejects.toThrow(/^runtime config key must be a dotted path such as bluebubbles\.password$/u)
    loadProduct("/opt/example/product.js", () => ({ product: { seamVersion: PRODUCT_SEAM_VERSION, id: "example", agents: ["helper"], topLevelConfigKeys: ["unraidReadApiKey"] } }))
    let fileSet: string
    try {
      fileSet = await setForHelper("unraidReadApiKey")
      await expect(setForHelper("bluebubbles")).rejects.toThrow("such as bluebubbles.password, or one of unraidReadApiKey")
    } finally {
      loadProduct(undefined)
    }
    expect(fileSet).toContain("stored unraidReadApiKey for helper")
    expect(fileSet).not.toContain("file-held-key")
    expect(readRuntimeSecret("helper", "runtime/machines/machine_config/config").config).toMatchObject({
      unraidReadApiKey: "file-held-key",
      bluebubbles: { password: "file-held-key" },
    })

    writeRuntimeConfig("Slugger", {
      bluebubbles: { serverUrl: "http://localhost:1234", password: "super-secret" },
    })
    resetRuntimeCredentialConfigCache()
    const prompted = await runOuroCli(["vault", "config", "set", "--agent", "Slugger", "--key", "teams.clientId"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        expect(question).toBe("Value for teams.clientId: ")
        return "teams-client-id"
      },
    }))
    expect(prompted).toContain("stored teams.clientId")
    expect(prompted).not.toContain("teams-client-id")

    const promptedSecret = await runOuroCli(["vault", "config", "set", "--agent", "Slugger", "--key", "integrations.perplexityApiKey"], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async (question) => {
        expect(question).toBe("Value for integrations.perplexityApiKey: ")
        return "pplx-hidden"
      },
    }))
    expect(promptedSecret).toContain("stored integrations.perplexityApiKey")
    expect(promptedSecret).not.toContain("pplx-hidden")
  })

  it("vault item set stores ordinary items with notes and hidden fields", async () => {
    emitTestEvent("provider cli vault item set")
    const bundlesRoot = makeTempDir("provider-cli-vault-item-bundles")
    const homeDir = makeTempDir("provider-cli-vault-item-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const prompted: string[] = []
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptSecret: async (question) => {
        prompted.push(question)
        return question.includes("secretApiKey") ? "porkbun-secret-key" : "porkbun-api-key"
      },
    })

    const result = await runOuroCli(
      [
        "vault", "item", "set",
        "--agent", "Slugger",
        "--item", "ops/porkbun/owner@example.test",
        "--secret-field", "apiKey",
        "--secret-field", "secretApiKey",
        "--public-field", "account=owner@example.test",
        "--note", "Account-level Porkbun key; DNS workflow bindings live outside this note.",
      ],
      deps,
    )

    expect(prompted).toEqual([
      "Secret field apiKey for ops/porkbun/owner@example.test: ",
      "Secret field secretApiKey for ops/porkbun/owner@example.test: ",
    ])
    expect(result).toContain("stored ordinary vault item for Slugger")
    expect(result).toContain("item: vault:Slugger:ops/porkbun/owner@example.test")
    expect(result).toContain("public fields: account")
    expect(result).toContain("secret fields: apiKey, secretApiKey")
    expect(result).toContain("notes: present")
    expect(result).toContain("secret values were not printed")
    expect(result).not.toContain("porkbun-api-key")
    expect(result).not.toContain("porkbun-secret-key")
    expect(mockVaultDeps.rawSecrets.has("Slugger:runtime/config")).toBe(false)

    const stored = mockVaultDeps.storedItems.get("Slugger:ops/porkbun/owner@example.test")
    expect(stored?.notes).toBe("Account-level Porkbun key; DNS workflow bindings live outside this note.")
    const payload = JSON.parse(stored?.password ?? "{}") as Record<string, unknown>
    expect(payload).toMatchObject({
      schemaVersion: 1,
      updatedAt: NOW,
      publicFields: { account: "owner@example.test" },
      secretFields: {
        apiKey: "porkbun-api-key",
        secretApiKey: "porkbun-secret-key",
      },
    })
    expect(payload).not.toHaveProperty("kind")

    const noPublicResult = await runOuroCli(
      [
        "vault", "item", "set",
        "--agent", "Slugger",
        "--item", "ops/custom/no-public",
        "--secret-field", "apiKey",
      ],
      makeCliDeps(homeDir, bundlesRoot, {
        now: () => Date.parse(NOW),
        promptSecret: async () => "no-public-secret",
      }),
    )
    expect(noPublicResult).toContain("public fields: none")
    expect(noPublicResult).toContain("secret fields: apiKey")
    expect(noPublicResult).not.toContain("no-public-secret")
  })

  describe("vault item set --secret-stdin", () => {
    const destination = ["vault", "item", "set", "--item", "ops/service"]
    const interactive = [...destination, "--secret-field", "key"]
    const args = [...interactive, "--secret-stdin"]
    const io: { stdin: Readable & { isTTY?: boolean } } = process

    let bundlesRoot: string

    beforeEach(() => {
      bundlesRoot = makeTempDir("vault-item-stdin")
      writeAgentConfig(bundlesRoot, "Slugger")
    })
    afterEach(() => vi.restoreAllMocks())

    it("accepts a pipe through the CLI gate and stores only the named secret without prompting or printing it", async () => {
      const argv = [...args, "--agent", "Slugger", "--public-field", "region=test", "--note", "rotation"]
      expect(gateCommandArgs(argv)).toEqual({ kind: "pass", args: argv })
      const promptSecret = vi.fn()
      const output: string[] = []
      const capture = (text: string) => output.push(text)
      const deps = makeCliDeps(os.homedir(), bundlesRoot, { promptSecret, writeStdout: capture, writeRaw: capture })
      const stdin = vi.spyOn(io, "stdin", "get")
      const unregister = registerGlobalLogSink((event) => capture(JSON.stringify(event)))
      try {
        for (const ending of ["", "\n", "\r\n"]) {
          const value = `  synthetic-${ending.length}-\u2603\nsecond line  `
          const bytes = Buffer.from(value + ending)
          const split = bytes.indexOf("\u2603") + 1
          stdin.mockReturnValue(Readable.from([bytes.subarray(0, split), bytes.subarray(split)]))
          const result = await runOuroCli(argv, deps)
          expect(result).toContain("item: vault:Slugger:ops/service")
          expect(result).toContain("secret fields: key")
          expect(output.join("")).not.toContain("synthetic-")
          const stored = mockVaultDeps.storedItems.get("Slugger:ops/service")
          expect(stored?.notes).toBe("rotation")
          expect(JSON.parse(stored?.password ?? "{}")).toMatchObject({ publicFields: { region: "test" }, secretFields: { key: value } })
        }
      } finally {
        unregister()
      }
      expect(promptSecret).not.toHaveBeenCalled()
    })

    it("refuses ambiguous destinations, reserved items and missing opt-in before reading the pipe", async () => {
      const stdin = vi.spyOn(io, "stdin", "get").mockReturnValue(Readable.from(["1\n"]))
      const promptInput = vi.fn()
      for (const agent of ["One", "Two"]) writeAgentConfig(bundlesRoot, agent)
      const deps = makeCliDeps(os.homedir(), bundlesRoot, { promptInput, listDiscoveredAgents: () => ["One", "Two"] })
      await expect(runOuroCli(args, deps)).rejects.toMatchObject({ code: "which-agent" })
      await expect(runOuroCli([...args, "--agent", "SerpentGuide"], deps)).rejects.toThrow("no persistent credential vault")
      await expect(runOuroCli(
        ["vault", "item", "set", "--item", "runtime/config", "--secret-field", "key", "--secret-stdin", "--agent", "One"], deps,
      )).rejects.toThrow("reserved")
      await expect(runOuroCli([...interactive, "--agent", "One"], deps)).rejects.toMatchObject({ code: "needs-terminal" })
      expect(promptInput).not.toHaveBeenCalled()
      expect(stdin).not.toHaveBeenCalled()
      expect(mockVaultDeps.storedItems.size).toBe(0)

      promptInput.mockResolvedValue("2")
      await expect(runOuroCli(interactive, { ...deps, promptSecret: async () => "typed" })).resolves.toContain("vault:Two:ops/service")
      expect(promptInput).toHaveBeenCalledOnce()
    })

    it("rejects malformed flags and never echoes a mistaken argument in gate errors or logs", () => {
      for (const argv of [
        [...args, "--secret-field", "other"], [...args, "--secret-field", "key"],
        [...args, "--template", "porkbun-api"], [...args, "--secret-stdin"],
        [...args, "--public-field", "key=public"], [...args, "--item", "other"],
        [...destination, "--secret-stdin"], [...args, "--prefix", "ops"],
        [...destination, "--secret-field", "--secret-stdin"],
        [...destination, "--secret-stdin", "--secret-field", "--note"],
        ["vault", "item", "status", "--item", "ops/service", "--secret-stdin"],
        ["vault", "item", "list", "--secret-stdin"],
      ]) {
        expect(() => parseOuroCommand(argv)).toThrow("--secret-stdin")
      }
      const inline = [...interactive, "--secret-stdin=misplaced"]
      expect(gateCommandArgs(["vault", "item", "list", "--secret-stdin"])).toMatchObject({ kind: "refuse" })
      expect(gateCommandArgs(inline)).toMatchObject({ kind: "refuse", message: expect.not.stringContaining("misplaced") })
      expect(redactCliArgs(inline).join(" ")).not.toContain("misplaced")
      expect(redactCliArgs([...args, "misplaced"]).join(" ")).not.toContain("misplaced")
      expect(() => parseOuroCommand([...args, "misplaced"])).toThrow("Usage:")
      expect(redactCliArgs(interactive)).toEqual(interactive)
    })

    it("never repeats a value typed on the command line, wherever it lands", () => {
      const values = ["misplaced", "-----BEGIN misplaced KEY-----", "--misplaced", "a=misplaced"]
      const flags = ["--secret-stdin", "--secret-stdn", "--secert-stdin", "--secrets", "--stdin", "-secret-stdin", "--secret-stdin-", "\u2014secret-stdin"]
      const lines = flags.flatMap((flag) => values.flatMap((value) => [
        ...[[flag, value], [`${flag}=${value}`], [`${flag}:${value}`], [`${flag}${value}`], [flag, "--note", "hi", value]].flatMap((tail) => [
          [...interactive, ...tail],
          [...tail, ...interactive],
          ["vault", ...tail, "item", "set"],
          ["valt", ...interactive.slice(1), ...tail],
          ["vault", "itme", ...interactive.slice(2), ...tail],
          ["valt", ...destination.slice(1), ...tail],
        ]),
        [...destination, "--secret-field", `key=${value}`, flag],
      ]))
      for (const line of lines) {
        const answers = [redactCliArgs(line).join(" ")]
        const gate = gateCommandArgs(line)
        // The entry point parses only what the gate passes.
        if (gate.kind === "refuse") answers.push(gate.message)
        else try {
          const parsed = parseOuroCommand(line)
          // A note is stored as typed; nothing else may carry the value further.
          answers.push(JSON.stringify({ ...parsed, note: undefined }))
        } catch (error) {
          answers.push(String(error))
        }
        expect(answers.join("\n"), line.join(" ")).not.toContain("misplaced")
      }
      for (const typed of ["--secret-stdin:misplaced", "--secret-stdinmisplaced", "--secret-stdn=misplaced"]) {
        expect(redactCliArgs(["clone", typed]).join(" ")).not.toContain("misplaced")
        expect(gateCommandArgs(["clone", typed])).toMatchObject({ kind: "refuse", message: expect.not.stringContaining("misplaced") })
      }
      for (const command of [["vault", "status"], ["vault", "item", "list"], ["vault", "item", "status"]]) {
        expect(gateCommandArgs([...command, "--no-such-flag"])).toMatchObject({ kind: "refuse", message: expect.stringContaining("--no-such-flag") })
        for (const typed of [["--secert-stdin=misplaced"], ["--secret-stdn", "--misplaced"], ["--stdin:misplaced"]]) {
          expect(gateCommandArgs([...command, ...typed])).toMatchObject({ kind: "refuse", message: expect.not.stringContaining("misplaced") })
        }
      }
      expect(gateCommandArgs(["vault", "--no-such-flag"])).toMatchObject({ kind: "refuse", message: expect.stringContaining("--no-such-flag") })
      for (const line of [
        ["vault", "config", "sett", "--key", "k", "--value", "-----BEGIN misplaced KEY-----"],
        ["vault", "itme", "set", "--item", "x", "--valu:misplaced"],
        ["vault", "--agent", "One", "item", "sett", "--valu:misplaced"],
        ["vault", "ops", "porkbn", "set", "--misplaced"],
      ]) {
        expect(gateCommandArgs(line)).toMatchObject({ kind: "refuse", message: expect.not.stringContaining("misplaced") })
      }
      expect(gateCommandArgs(["clone", "--brnch=main"])).toMatchObject({ kind: "refuse", message: expect.stringContaining("--brnch=\u2026") })
    })

    it("rejects a terminal, blank, invalid, oversized or broken input without prompting or writing", async () => {
      const promptSecret = vi.fn()
      const deps = makeCliDeps(os.homedir(), bundlesRoot, { promptSecret, listDiscoveredAgents: () => ["Slugger"] })
      const stdin = vi.spyOn(io, "stdin", "get")
      stdin.mockReturnValue(Object.assign(Readable.from([]), { isTTY: true }))
      await expect(runOuroCli(args, deps)).rejects.toThrow("terminal")
      for (const invalid of [Buffer.alloc(0), Buffer.from(" \t\r\n"), Buffer.from([0xff]), Buffer.from("abc\0def")]) {
        stdin.mockReturnValue(Readable.from([invalid]))
        await expect(runOuroCli(args, deps)).rejects.toThrow("--secret-stdin")
      }
      const boundary = Buffer.alloc(64 * 1024, 65)
      stdin.mockReturnValue(Readable.from([boundary, Buffer.from("\n")]))
      await expect(runOuroCli(args, deps)).rejects.toThrow("exceeds 64 KiB")
      stdin.mockReturnValue(new Readable({ read() { this.destroy(new Error("synthetic-read-detail")) } }))
      await expect(runOuroCli(args, deps)).rejects.toThrow(/^Could not read --secret-stdin\. Check the pipe and retry\.$/)
      expect(promptSecret).not.toHaveBeenCalled()
      expect(mockVaultDeps.storedItems.size).toBe(0)
      stdin.mockReturnValue(Readable.from([boundary]))
      await expect(runOuroCli(args, deps)).resolves.toContain("stored ordinary vault item for Slugger")
    })

    it("does not expose backend diagnostics containing the piped payload or report success", async () => {
      const output: string[] = []
      const deps = makeCliDeps(os.homedir(), bundlesRoot, { writeStdout: (text) => output.push(text) })
      vi.spyOn(io, "stdin", "get").mockReturnValue(Readable.from(["synthetic-pipe-value"]))
      vi.spyOn(mockVaultDeps.rawSecrets, "set")
        .mockImplementationOnce((_name, payload) => { throw new Error(payload) })
        .mockImplementationOnce(() => { throw new Error("vault unavailable") })
      const unregister = registerGlobalLogSink((event) => output.push(JSON.stringify(event)))
      try {
        await expect(runOuroCli([...args, "--agent", "Slugger"], deps)).rejects.toThrow(/^Could not confirm the vault write\. Run ouro vault status --agent Slugger before retrying\.$/)
      } finally {
        unregister()
      }
      expect(output.join("")).not.toMatch(/synthetic-pipe-value|stored ordinary vault item/)
      await expect(runOuroCli([...interactive, "--agent", "Slugger"], { ...deps, promptSecret: async () => "typed" }))
        .rejects.toThrow("vault unavailable")
    })
  })

  it("vault item set supports templates without making provider-specific credential species", async () => {
    emitTestEvent("provider cli vault item template")
    const bundlesRoot = makeTempDir("provider-cli-vault-item-template-bundles")
    const homeDir = makeTempDir("provider-cli-vault-item-template-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const prompted: string[] = []
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptSecret: async (question) => {
        prompted.push(question)
        return question.includes("secretApiKey") ? "templated-secret-key" : "templated-api-key"
      },
    })

    const result = await runOuroCli(
      [
        "vault", "item", "set",
        "--agent", "Slugger",
        "--item", "ops/porkbun/template-account",
        "--template", "porkbun-api",
        "--secret-field", "apiKey",
        "--public-field", "account=owner@example.test",
      ],
      deps,
    )

    expect(prompted).toEqual([
      "Secret field apiKey for ops/porkbun/template-account: ",
      "Secret field secretApiKey for ops/porkbun/template-account: ",
    ])
    expect(result).toContain("stored ordinary vault item")
    expect(result).toContain("notes: absent")
    const stored = mockVaultDeps.storedItems.get("Slugger:ops/porkbun/template-account")
    const payload = JSON.parse(stored?.password ?? "{}") as Record<string, unknown>
    expect(payload).toMatchObject({
      schemaVersion: 1,
      updatedAt: NOW,
      publicFields: { account: "owner@example.test" },
      secretFields: {
        apiKey: "templated-api-key",
        secretApiKey: "templated-secret-key",
      },
    })
    expect(payload).not.toHaveProperty("kind")
  })

  it("vault item reports status and lists metadata without exposing secrets", async () => {
    emitTestEvent("provider cli vault item status list")
    const bundlesRoot = makeTempDir("provider-cli-vault-item-status-list-bundles")
    const homeDir = makeTempDir("provider-cli-vault-item-status-list-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    mockVaultDeps.credentialProbeGet.mockResolvedValueOnce({
      domain: "ops/custom/service",
      username: "agent@example.com",
      notes: "human context",
      createdAt: NOW,
    })
    const present = await runOuroCli(
      ["vault", "item", "status", "--agent", "Slugger", "--item", "ops/custom/service"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(present).toContain("item: vault:Slugger:ops/custom/service")
    expect(present).toContain("status: present")
    expect(present).toContain("username: agent@example.com")
    expect(present).toContain("notes: present")
    expect(present).toContain("secret values were not printed")
    expect(present).not.toContain("porkbun-api-key")

    mockVaultDeps.credentialProbeGet.mockResolvedValueOnce(null)
    const missing = await runOuroCli(
      ["vault", "item", "status", "--agent", "Slugger", "--item", "ops/missing/service"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(missing).toContain("status: missing")
    expect(missing).not.toContain("username:")

    mockVaultDeps.credentialProbeList.mockResolvedValueOnce([
      { domain: "runtime/config", createdAt: NOW },
      { domain: "ops/custom/z", createdAt: NOW },
      { domain: "ops/custom/a", createdAt: NOW },
    ])
    const listed = await runOuroCli(
      ["vault", "item", "list", "--agent", "Slugger", "--prefix", "ops/custom"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(listed).toContain("prefix: ops/custom")
    expect(listed).toContain("items: ops/custom/a, ops/custom/z")
    expect(listed).not.toContain("runtime/config")
    expect(listed).toContain("secret values were not printed")

    mockVaultDeps.credentialProbeList.mockResolvedValueOnce([
      { domain: "runtime/config", createdAt: NOW },
      { domain: "ops/custom/z", createdAt: NOW },
      { domain: "ops/custom/a", createdAt: NOW },
    ])
    const listedTrailingPrefix = await runOuroCli(
      ["vault", "item", "list", "--agent", "Slugger", "--prefix", "ops/custom/"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(listedTrailingPrefix).toContain("prefix: ops/custom/")
    expect(listedTrailingPrefix).toContain("items: ops/custom/a, ops/custom/z")
    expect(listedTrailingPrefix).not.toContain("runtime/config")

    mockVaultDeps.credentialProbeList.mockResolvedValueOnce([
      { domain: "runtime/config", createdAt: NOW },
      { domain: "ops/custom/z", createdAt: NOW },
      { domain: "ops/custom/a", createdAt: NOW },
    ])
    const listedWithoutPrefix = await runOuroCli(
      ["vault", "item", "list", "--agent", "Slugger"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(listedWithoutPrefix).not.toContain("prefix:")
    expect(listedWithoutPrefix).toContain("items: ops/custom/a, ops/custom/z, runtime/config")
    expect(listedWithoutPrefix).toContain("secret values were not printed")
  })

  it("vault copies-key keeps one key for all of an agent's copies in its vault and never prints it", async () => {
    emitTestEvent("provider cli vault copies-key")
    const homeDir = makeTempDir("provider-cli-vault-copies-key-home")
    const machine = () => {
      const bundlesRoot = makeTempDir("provider-cli-vault-copies-key-bundles")
      writeAgentConfig(bundlesRoot, "Slugger")
      return { bundlesRoot, file: path.join(bundlesRoot, "Slugger.ouro", "state", "copies.key") }
    }
    const item = "Slugger:runtime/copies-key"
    mockVaultDeps.credentialProbeGet.mockImplementation(async () =>
      mockVaultDeps.rawSecrets.has(item) ? { domain: "runtime/copies-key", createdAt: NOW } : null)
    const run = (bundlesRoot: string) =>
      runOuroCli(["vault", "copies-key", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))

    const first = machine()
    const made = await run(first.bundlesRoot)
    const key = mockVaultDeps.rawSecrets.get(item)!
    expect(Buffer.from(key, "base64")).toHaveLength(32)
    expect(fs.readFileSync(first.file, "utf-8")).toBe(`${key}\n`)
    if (process.platform !== "win32") expect(fs.statSync(first.file).mode & 0o777).toBe(0o600)
    expect(made).toContain("put Slugger's copies key in the vault")
    expect(made).not.toContain(key)
    expect(await run(first.bundlesRoot)).toContain("this machine already had it")

    // A later copy that made a key of its own takes the vault's.
    const second = machine()
    fs.mkdirSync(path.dirname(second.file), { recursive: true })
    fs.writeFileSync(second.file, `${Buffer.alloc(32, 7).toString("base64")}\n`)
    expect(await run(second.bundlesRoot)).toContain("Slugger's copies key is in the vault")
    expect(fs.readFileSync(second.file, "utf-8")).toBe(`${key}\n`)

    // The first copy's own key goes into an empty vault.
    mockVaultDeps.rawSecrets.delete(item)
    await run(second.bundlesRoot)
    expect(mockVaultDeps.rawSecrets.get(item)).toBe(key)

    const renewed = await runOuroCli(["vault", "copies-key", "--agent", "Slugger", "--new"], makeCliDeps(homeDir, first.bundlesRoot))
    const next = mockVaultDeps.rawSecrets.get(item)!
    expect(next).not.toBe(key)
    expect(renewed).toContain("put Slugger's new copies key in the vault")
    expect(fs.readFileSync(first.file, "utf-8")).toBe(`${next}\n`)

    mockVaultDeps.rawSecrets.set(item, "short")
    await expect(run(second.bundlesRoot)).rejects.toThrow("does not hold a 32-byte key")
    expect(fs.readFileSync(second.file, "utf-8")).toBe(`${key}\n`)

    await expect(runOuroCli(["vault", "copies-key", "--agent", "SerpentGuide"], makeCliDeps(homeDir, first.bundlesRoot)))
      .rejects.toThrow("no copies")
    expect(parseOuroCommand(["vault", "copies-key"])).toEqual({ kind: "vault.copies-key" })
    expect(parseOuroCommand(["vault", "copies-key", "--new"])).toEqual({ kind: "vault.copies-key", fresh: true })
    expect(() => parseOuroCommand(["vault", "copies-key", "extra"])).toThrow("Usage: ouro vault copies-key")
    await expect(runOuroCli(
      ["vault", "item", "set", "--agent", "Slugger", "--item", "runtime/copies-key", "--secret-field", "password"],
      makeCliDeps(homeDir, first.bundlesRoot),
    )).rejects.toThrow("Use ouro vault copies-key")
  })

  it("shares a vault item with the agent's people and says what it did", async () => {
    const run = (agent: string) => runOuroCli(["vault", "share", "--agent", agent, "--item", "ops/box"], makeCliDeps(homeDir, bundlesRoot))
    const { homeDir, bundlesRoot } = { homeDir: makeTempDir("share-home"), bundlesRoot: makeTempDir("share-bundles") }
    writeAgentConfig(bundlesRoot, "Slugger")
    const shared = { name: "Slugger/ops/box", organization: "Home", collection: "agents" }
    const where = '"Slugger/ops/box" in collection "agents" of "Home"'
    shareSecret.mockResolvedValueOnce({ ...shared, outcome: "added" })
    expect(await run("Slugger")).toBe(`added ${where}\nfrom: vault:Slugger:ops/box\nread back from Bitwarden: the values match\nsecret values were not printed`)
    expect(shareSecret).toHaveBeenCalledWith("Slugger", "ops/box", undefined, { website: undefined, name: undefined })
    shareSecret.mockResolvedValueOnce({ ...shared, username: "me", outcome: "updated" })
    const bare = await run("Slugger")
    expect(bare).toContain(`updated ${where}`)
    expect(bare).toContain('no website, so no password manager will offer it. If people sign in with it, add one: ouro vault share --agent Slugger --item ops/box --website <url> --why "<who asked you, and what they said>"')
    shareSecret.mockResolvedValueOnce({ ...shared, username: "me", website: "box.example.test", outcome: "updated" })
    expect(await run("Slugger")).toMatch(/^website: box\.example\.test$/m)
    shareSecret.mockResolvedValueOnce({ ...shared, kept: ["website", "name"], outcome: "unchanged" })
    expect(await run("Slugger")).toContain("kept the copy's own website and name, not the one given: a person may have chosen it, so ask them before it changes")
    shareSecret.mockResolvedValueOnce({ ...shared, outcome: "unchanged" })
    const same = await run("Slugger")
    expect(same).toContain(`${where} already has the same values; nothing was written`)
    expect(same).not.toContain("read back")
    await expect(run("SerpentGuide")).rejects.toThrow("nothing to share")
    expect(parseOuroCommand(["vault", "share", "--item", "ops/box"])).toEqual({ kind: "vault.share", item: "ops/box" })
    expect(parseOuroCommand(["vault", "share", "--item", "ops/box", "--name", "Box", "--website", "box.example.test"])).toEqual({ kind: "vault.share", item: "ops/box", name: "Box", website: "box.example.test" })
    for (const args of [[], ["--item"], ["ops/box"], ["--item", "ops/box", "extra"], ["--item", "ops/box", "--website"], ["--item", "ops/box", "--name"]]) {
      expect(() => parseOuroCommand(["vault", "share", ...args])).toThrow("Usage: ouro vault share")
    }
  })

  it("prints the logins shared with an agent, or fails with the reason and its code", async () => {
    const { homeDir, bundlesRoot } = { homeDir: makeTempDir("shared-login-home"), bundlesRoot: makeTempDir("shared-login-bundles") }
    writeAgentConfig(bundlesRoot, "Slugger")
    const run = (...args: string[]) => runOuroCli(["vault", "shared-login", "--agent", "Slugger", ...args], makeCliDeps(homeDir, bundlesRoot))
    readSharedLogin.mockResolvedValueOnce({ text: "the list" })
    expect(await run()).toBe("the list")
    expect(readSharedLogin).toHaveBeenLastCalledWith("Slugger", "")
    for (const code of ["shared-logins-not-set-up", "shared-login-not-found", "shared-login-ambiguous", "shared-logins-read-failed"]) {
      readSharedLogin.mockResolvedValueOnce({ text: "why", code })
      await expect(run("--item", "github.com")).rejects.toMatchObject({ message: "why", code })
      expect(readSharedLogin).toHaveBeenLastCalledWith("Slugger", "github.com")
    }
    expect(parseOuroCommand(["vault", "shared-login"])).toEqual({ kind: "vault.shared-login" })
    for (const args of [["--item"], ["github.com"], ["--item", "github.com", "extra"]]) {
      expect(() => parseOuroCommand(["vault", "shared-login", ...args])).toThrow("Usage: ouro vault shared-login")
    }
  })

  it("hands v2 the Copilot credential from the vault only through a pipe, with a code for each failure", async () => {
    const { homeDir, bundlesRoot } = { homeDir: makeTempDir("provider-credential-home"), bundlesRoot: makeTempDir("provider-credential-bundles") }
    writeAgentConfig(bundlesRoot, "Slugger")
    const run = (overrides: Partial<OuroCliDeps> = {}, agent = "Slugger") =>
      runOuroCli(["vault", "provider-credential", "--agent", agent], makeCliDeps(homeDir, bundlesRoot, { isTTY: false, ...overrides }))
    const stdoutIsTTY = Object.getOwnPropertyDescriptor(process.stdout, "isTTY")
    const poolPath = "vault:Slugger:providers/*"
    const holding = (credentials: Record<string, string>, config: Record<string, string> = {}) =>
      mockProviderCredentials.pools.set("Slugger", {
        ok: true,
        poolPath,
        pool: {
          schemaVersion: 1,
          updatedAt: NOW,
          providers: {
            "github-copilot": {
              provider: "github-copilot", revision: "r1", updatedAt: NOW,
              credentials, config, provenance: { source: "auth-flow", updatedAt: NOW },
            },
          },
        },
      })

    try {
      await expect(run()).rejects.toMatchObject({ code: "provider-item-missing" })
      mockProviderCredentials.pools.set("Slugger", { ok: false, reason: "unavailable", poolPath, error: "vault login refused" })
      await expect(run()).rejects.toMatchObject({ message: "vault login refused", code: "vault-read-failed" })
      holding({ githubToken: " " })
      await expect(run()).rejects.toThrow("no compatible v2 credential")

      holding({ githubToken: "gho_synthetic" }, { baseUrl: "https://copilot-api.example.ghe.com" })
      const written: string[] = []
      expect(JSON.parse(await run({ writeStdout: text => written.push(text) })))
        .toEqual({ githubToken: "gho_synthetic", baseUrl: "https://copilot-api.example.ghe.com" })
      expect(written).toHaveLength(1)

      const shown: string[] = []
      await expect(run({ isTTY: true, writeStdout: text => shown.push(text) })).rejects.toMatchObject({ code: "private-protocol-required" })
      expect(shown).toEqual([])
      Object.defineProperty(process.stdout, "isTTY", { configurable: true, value: true })
      await expect(run({ isTTY: undefined, writeStdout: text => shown.push(text) })).rejects.toMatchObject({ code: "private-protocol-required" })
      expect(shown).toEqual([])
      await expect(run({}, "SerpentGuide")).rejects.toThrow("no provider credentials")
    } finally {
      if (stdoutIsTTY) Object.defineProperty(process.stdout, "isTTY", stdoutIsTTY)
      else Reflect.deleteProperty(process.stdout, "isTTY")
      mockProviderCredentials.pools.delete("Slugger")
    }
    expect(parseOuroCommand(["vault", "provider-credential"])).toEqual({ kind: "vault.provider-credential" })
    expect(parseOuroCommand(["vault", "provider-credential", "--save-from", "/dev/stdin"]))
      .toEqual({ kind: "vault.provider-credential", saveFrom: "/dev/stdin" })
    for (const args of [["github-copilot"], ["--save-from"], ["--save-from", "/a", "extra"]]) {
      expect(() => parseOuroCommand(["vault", "provider-credential", ...args])).toThrow("Usage: ouro vault provider-credential")
    }
  })

  it("saves the Copilot credential ouro-v2 auth was given in the vault, without printing it", async () => {
    const { homeDir, bundlesRoot } = { homeDir: makeTempDir("provider-credential-save-home"), bundlesRoot: makeTempDir("provider-credential-save-bundles") }
    writeAgentConfig(bundlesRoot, "Slugger")
    const file = path.join(homeDir, "credential")
    const save = (text: string, agent = "Slugger") => {
      fs.writeFileSync(file, text)
      return runOuroCli(["vault", "provider-credential", "--agent", agent, "--save-from", file], makeCliDeps(homeDir, bundlesRoot, { isTTY: true }))
    }
    const item = "Slugger:providers/github-copilot"
    const saved = () => JSON.parse(mockVaultDeps.rawSecrets.get(item) ?? "{}")
    try {
      const said = await save('{"token":"gho_synthetic_saved","base_url":"https://copilot-api.example.ghe.com"}')
      expect(said).toBe("saved Slugger's github-copilot credential in the vault\nitem: vault:Slugger:providers/github-copilot\nsecret values were not printed")
      expect(saved()).toMatchObject({
        provider: "github-copilot",
        credentials: { githubToken: "gho_synthetic_saved" },
        config: { baseUrl: "https://copilot-api.example.ghe.com" },
        provenance: { source: "manual" },
      })
      await save("gho_synthetic_bare\n")
      expect(saved()).toMatchObject({ credentials: { githubToken: "gho_synthetic_bare" }, config: {} })

      for (const text of ['{"token":"t","integration_id":"x"}', "{nope", "{}x", '{"baseUrl":"https://a"}', '{"token":"t","baseUrl":" "}']) {
        await expect(save(text)).rejects.toMatchObject({ code: "provider-credential-unsupported" })
      }
      await expect(save("   ")).rejects.toMatchObject({ code: "provider-credential-unsupported" })
      expect(saved()).toMatchObject({ credentials: { githubToken: "gho_synthetic_bare" } })

      vi.spyOn(mockVaultDeps.rawSecrets, "set").mockImplementationOnce(() => { throw new Error("vault went away") })
      await expect(save("gho_synthetic_late")).rejects.toMatchObject({ code: "vault-write-failed" })
      await expect(save("gho_synthetic", "SerpentGuide")).rejects.toThrow("no provider credentials")
    } finally {
      mockVaultDeps.rawSecrets.delete(item)
      mockVaultDeps.storedItems.delete(item)
    }
  })

  it("keeps an A2A key in the vault and hands it back only through a pipe, with a code for each failure", async () => {
    const { homeDir, bundlesRoot } = { homeDir: makeTempDir("a2a-key-home"), bundlesRoot: makeTempDir("a2a-key-bundles") }
    writeAgentConfig(bundlesRoot, "Slugger")
    const run = (args: string[], overrides: Partial<OuroCliDeps> = {}, agent = "Slugger") =>
      runOuroCli(["vault", "a2a-key", "--agent", agent, ...args], makeCliDeps(homeDir, bundlesRoot, { isTTY: false, ...overrides }))
    // The key for a seed of 32 sevens, as sense-a2a makes it.
    const seed = Buffer.alloc(32, 7).toString("base64url")
    const did = "did:key:z6MkvDqGT54cXesYGvABpF1UapVNwjCqRcafi4Px6Thv5T3Z"
    const item = `runtime/a2a-keys/${did.slice("did:key:".length)}`
    const stored = `Slugger:${item}`
    const file = path.join(homeDir, "key.json")
    const save = (text: string, overrides: Partial<OuroCliDeps> = {}) => {
      fs.writeFileSync(file, text)
      return run(["--save-from", file], overrides)
    }
    const stdoutIsTTY = Object.getOwnPropertyDescriptor(process.stdout, "isTTY")
    mockVaultDeps.credentialProbeGet.mockImplementation(async () =>
      mockVaultDeps.storedItems.has(stored) ? { domain: item, createdAt: NOW } : null)
    try {
      await expect(run(["--did", did])).rejects.toMatchObject({ code: "a2a-key-missing" })
      expect(await save(JSON.stringify({ version: 1, did, seed }), { isTTY: true }))
        .toBe(`saved Slugger's A2A key in the vault\ndid: ${did}\nitem: vault:Slugger:${item}\nsecret values were not printed`)
      const record = mockVaultDeps.storedItems.get(stored)
      expect(await save(JSON.stringify({ version: 1, did, seed }, null, 2))).toContain("the vault already has Slugger's A2A key")
      expect(mockVaultDeps.storedItems.get(stored)).toBe(record)

      const written: string[] = []
      expect(JSON.parse(await run(["--did", did], { writeStdout: text => written.push(text) }))).toEqual({ version: 1, did, seed })
      expect(written).toHaveLength(1)
      const shown: string[] = []
      await expect(run(["--did", did], { isTTY: true, writeStdout: text => shown.push(text) })).rejects.toMatchObject({ code: "private-protocol-required" })
      Object.defineProperty(process.stdout, "isTTY", { configurable: true, value: true })
      await expect(run(["--did", did], { isTTY: undefined, writeStdout: text => shown.push(text) })).rejects.toMatchObject({ code: "private-protocol-required" })
      expect(shown).toEqual([])
      await expect(run(["--did", "did:web:example.com"])).rejects.toMatchObject({ code: "usage" })

      const other = Buffer.alloc(32, 8).toString("base64url")
      for (const text of ["{nope", "null", "{}", JSON.stringify({ did, seed: "c2hvcnQ" }), JSON.stringify({ did, seed: other })]) {
        const refused = await save(text).catch((error: Error) => error)
        expect(refused).toMatchObject({ code: "a2a-key-unsupported" })
        expect(String(refused)).not.toContain(other)
      }
      expect(JSON.parse(mockVaultDeps.rawSecrets.get(stored)!)).toEqual({ version: 1, did, seed })

      vi.spyOn(mockVaultDeps.rawSecrets, "get").mockImplementationOnce(() => { throw new Error("vault login refused") })
      await expect(run(["--did", did])).rejects.toMatchObject({ message: "vault login refused", code: "vault-read-failed" })
      mockVaultDeps.rawSecrets.delete(stored)
      mockVaultDeps.storedItems.delete(stored)
      vi.spyOn(mockVaultDeps.rawSecrets, "set").mockImplementationOnce(() => { throw Object.assign(new Error("vault went away"), { code: "ETIMEDOUT" }) })
      await expect(save(JSON.stringify({ did, seed }))).rejects.toMatchObject({ message: "vault went away", code: "vault-write-failed" })
      await expect(run(["--did", did], {}, "SerpentGuide")).rejects.toThrow("no A2A key")
      await expect(runOuroCli(["vault", "item", "set", "--agent", "Slugger", "--item", item, "--secret-field", "seed"], makeCliDeps(homeDir, bundlesRoot)))
        .rejects.toThrow("sense-a2a saves its key there by itself")
    } finally {
      if (stdoutIsTTY) Object.defineProperty(process.stdout, "isTTY", stdoutIsTTY)
      else Reflect.deleteProperty(process.stdout, "isTTY")
      mockVaultDeps.rawSecrets.delete(stored)
      mockVaultDeps.storedItems.delete(stored)
    }
    expect(parseOuroCommand(["vault", "a2a-key", "--did", did])).toEqual({ kind: "vault.a2a-key", did })
    expect(parseOuroCommand(["vault", "a2a-key", "--save-from", "/dev/stdin"])).toEqual({ kind: "vault.a2a-key", saveFrom: "/dev/stdin" })
    for (const args of [[], ["--did"], ["--seed", "x"], ["--did", did, "extra"]]) {
      expect(() => parseOuroCommand(["vault", "a2a-key", ...args])).toThrow("Usage: ouro vault a2a-key")
    }
  })

  it("vault item set guards hidden entry, blank secrets, SerpentGuide, and harness-managed item names", async () => {
    emitTestEvent("provider cli vault item guards")
    const bundlesRoot = makeTempDir("provider-cli-vault-item-guards-bundles")
    const homeDir = makeTempDir("provider-cli-vault-item-guards-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli(
      ["vault", "item", "set", "--agent", "Slugger", "--item", "ops/custom/service", "--secret-field", "apiKey"],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toThrow("Vault item secret entry requires an interactive terminal")
    await expect(runOuroCli(
      ["vault", "item", "set", "--agent", "Slugger", "--item", "ops/custom/service", "--secret-field", "apiKey"],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toMatchObject({ code: "needs-terminal" })

    await expect(runOuroCli(
      ["vault", "item", "set", "--agent", "Slugger", "--item", "ops/custom/service", "--secret-field", "apiKey"],
      makeCliDeps(homeDir, bundlesRoot, {
        promptSecret: async () => "   ",
      }),
    )).rejects.toThrow("Secret field apiKey cannot be blank")

    await expect(runOuroCli(
      ["vault", "item", "set", "--agent", "SerpentGuide", "--item", "ops/custom/service", "--secret-field", "apiKey"],
      makeCliDeps(homeDir, bundlesRoot, {
        promptSecret: async () => "secret",
      }),
    )).rejects.toThrow("SerpentGuide has no persistent credential vault")

    const prompted: string[] = []
    await expect(runOuroCli(
      ["vault", "item", "set", "--agent", "Slugger", "--item", "runtime/config", "--secret-field", "apiKey"],
      makeCliDeps(homeDir, bundlesRoot, {
        promptSecret: async (question) => {
          prompted.push(question)
          return "secret"
        },
      }),
    )).rejects.toThrow("reserved for harness-managed workflows")
    expect(prompted).toEqual([])

    await expect(runOuroCli(
      ["vault", "item", "set", "--agent", "Slugger", "--item", "providers/openai-codex", "--secret-field", "apiKey"],
      makeCliDeps(homeDir, bundlesRoot, {
        promptSecret: async () => "secret",
      }),
    )).rejects.toThrow("Use ouro auth or ouro connect")

    const serpentStatus = await runOuroCli(
      ["vault", "item", "status", "--agent", "SerpentGuide", "--item", "ops/custom/service"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(serpentStatus).toContain("SerpentGuide has no persistent credential vault")

    const serpentList = await runOuroCli(
      ["vault", "item", "list", "--agent", "SerpentGuide"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(serpentList).toContain("SerpentGuide has no persistent credential vault")
  })

  it("vault ops porkbun is a deprecated compatibility alias for an ordinary vault item", async () => {
    emitTestEvent("provider cli vault ops porkbun")
    const bundlesRoot = makeTempDir("provider-cli-vault-ops-porkbun-bundles")
    const homeDir = makeTempDir("provider-cli-vault-ops-porkbun-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const prompted: string[] = []
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptSecret: async (question) => {
        prompted.push(question)
        return question.includes("Secret") ? "porkbun-secret-key" : "porkbun-api-key"
      },
    })

    const result = await runOuroCli(
      ["vault", "ops", "porkbun", "set", "--agent", "Slugger", "--account", "owner@example.test"],
      deps,
    )

    expect(prompted).toEqual([
      "Porkbun API key for owner@example.test: ",
      "Porkbun Secret API key for owner@example.test: ",
    ])
    expect(result).toContain("deprecated compatibility alias")
    expect(result).toContain("ouro vault item set --template porkbun-api")
    expect(result).toContain("stored ordinary vault item for Slugger")
    expect(result).toContain("ops/registrars/porkbun/accounts/owner@example.test")
    expect(result).toContain("account: owner@example.test")
    expect(result).toContain("secret values were not printed")
    expect(result).not.toContain("authority:")
    expect(result).not.toContain("ops credentials")
    expect(result).not.toContain("porkbun-api-key")
    expect(result).not.toContain("porkbun-secret-key")
    expect(mockVaultDeps.rawSecrets.has("Slugger:runtime/config")).toBe(false)

    const stored = mockVaultDeps.storedItems.get("Slugger:ops/registrars/porkbun/accounts/owner@example.test")
    const payload = JSON.parse(stored?.password ?? "{}") as Record<string, unknown>
    expect(payload).toMatchObject({
      schemaVersion: 1,
      updatedAt: NOW,
      publicFields: { account: "owner@example.test" },
      secretFields: {
        apiKey: "porkbun-api-key",
        secretApiKey: "porkbun-secret-key",
      },
    })
    expect(payload).not.toHaveProperty("kind")
  })

  it("vault ops porkbun status reports presence without exposing secrets", async () => {
    emitTestEvent("provider cli vault ops porkbun status")
    const bundlesRoot = makeTempDir("provider-cli-vault-ops-porkbun-status-bundles")
    const homeDir = makeTempDir("provider-cli-vault-ops-porkbun-status-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const itemName = "ops/registrars/porkbun/accounts/owner@example.test"

    mockVaultDeps.credentialProbeGet.mockResolvedValueOnce({
      domain: itemName,
      username: "owner@example.test",
      createdAt: NOW,
    })
    const present = await runOuroCli(
      ["vault", "ops", "porkbun", "status", "--agent", "Slugger", "--account", "owner@example.test"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(present).toContain("deprecated compatibility alias")
    expect(present).toContain("agent: Slugger")
    expect(present).toContain(`ordinary vault item: vault:Slugger:${itemName}`)
    expect(present).toContain("status: present")
    expect(present).toContain("account: owner@example.test")
    expect(present).toContain("secret values were not printed")
    expect(present).not.toContain("authority:")
    expect(present).not.toContain("porkbun-api-key")

    mockVaultDeps.credentialProbeGet.mockResolvedValueOnce(null)
    const missing = await runOuroCli(
      ["vault", "ops", "porkbun", "status", "--agent", "Slugger", "--account", "missing@example.com"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(missing).toContain("status: missing")
    expect(missing).not.toContain("account:")

    const emptyList = await runOuroCli(
      ["vault", "ops", "porkbun", "status", "--agent", "Slugger"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(emptyList).toContain("items: none stored")

    mockVaultDeps.credentialProbeList.mockResolvedValueOnce([
      { domain: "runtime/config", createdAt: NOW },
      { domain: "ops/registrars/porkbun/accounts/z@example.com", createdAt: NOW },
      { domain: "ops/registrars/porkbun/accounts/a@example.com", createdAt: NOW },
    ])
    const listed = await runOuroCli(
      ["vault", "ops", "porkbun", "status", "--agent", "Slugger"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(listed).toContain("items: ops/registrars/porkbun/accounts/a@example.com, ops/registrars/porkbun/accounts/z@example.com")
    expect(listed).not.toContain("runtime/config")
  })

  it("vault ops porkbun protects the owning vault boundary and hidden-entry validation", async () => {
    emitTestEvent("provider cli vault ops porkbun guards")
    const bundlesRoot = makeTempDir("provider-cli-vault-ops-porkbun-guards-bundles")
    const homeDir = makeTempDir("provider-cli-vault-ops-porkbun-guards-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli(
      ["vault", "ops", "porkbun", "set", "--agent", "Slugger", "--account", "owner@example.test"],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toThrow("Porkbun ops credential entry requires an interactive terminal")

    await expect(runOuroCli(
      ["vault", "ops", "porkbun", "set", "--agent", "Slugger", "--account", "owner@example.test"],
      makeCliDeps(homeDir, bundlesRoot, {
        promptSecret: async () => "   ",
      }),
    )).rejects.toThrow("Porkbun API key cannot be blank")

    const answers = ["porkbun-api-key", "   "]
    await expect(runOuroCli(
      ["vault", "ops", "porkbun", "set", "--agent", "Slugger", "--account", "owner@example.test"],
      makeCliDeps(homeDir, bundlesRoot, {
        promptSecret: async () => answers.shift() ?? "",
      }),
    )).rejects.toThrow("Porkbun Secret API key cannot be blank")

    await expect(runOuroCli(
      ["vault", "ops", "porkbun", "set", "--agent", "SerpentGuide", "--account", "owner@example.test"],
      makeCliDeps(homeDir, bundlesRoot, {
        promptSecret: async () => "porkbun-api-key",
      }),
    )).rejects.toThrow("SerpentGuide has no persistent credential vault")

    const serpentStatus = await runOuroCli(
      ["vault", "ops", "porkbun", "status", "--agent", "SerpentGuide"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(serpentStatus).toContain("SerpentGuide has no persistent credential vault")
    expect(serpentStatus).toContain("owning agent vault")
  })

  it("dns workflow plan resolves a binding-backed vault item without leaking secrets", async () => {
    emitTestEvent("provider cli dns workflow plan")
    const bundlesRoot = makeTempDir("provider-cli-dns-plan-bundles")
    const homeDir = makeTempDir("provider-cli-dns-plan-home")
    const repoRoot = makeTempDir("provider-cli-dns-plan-repo")
    writeAgentConfig(bundlesRoot, "Slugger")
    const bindingPath = path.join(repoRoot, "infra", "dns", "ouro.bot.binding.json")
    const outputPath = path.join(repoRoot, "artifacts", "dns-plan.json")
    fs.mkdirSync(path.dirname(bindingPath), { recursive: true })
    fs.writeFileSync(bindingPath, `${JSON.stringify({
      workflow: "dns",
      domain: "ouro.bot",
      driver: "porkbun",
      credentialItem: "ops/registrars/porkbun/accounts/owner@example.test",
      resources: { records: [{ type: "A", name: "mx1" }, { type: "MX", name: "@" }] },
      desired: {
        records: [
          { type: "A", name: "mx1", content: "20.10.114.197", ttl: 600 },
          { type: "MX", name: "@", content: "mx1.ouro.bot", priority: 10, ttl: 600 },
        ],
      },
    }, null, 2)}\n`, "utf-8")
    mockVaultDeps.rawSecrets.set("Slugger:ops/registrars/porkbun/accounts/owner@example.test", JSON.stringify({
      secretFields: {
        apiKey: "porkbun-api-key",
        secretApiKey: "porkbun-secret-key",
      },
    }))
    fetchMock.mockImplementation(async (input: RequestInfo | URL, init?: RequestInit) => {
      expect(fetchRequestUrl(input)).toBe("https://api.porkbun.com/api/json/v3/dns/retrieve/ouro.bot")
      expect(init?.method).toBe("GET")
      expect(fetchHeader(init, "X-API-Key")).toBe("porkbun-api-key")
      expect(fetchHeader(init, "X-Secret-API-Key")).toBe("porkbun-secret-key")
      return mockJsonResponse({
        status: "SUCCESS",
        records: [
          { id: "mx-old", type: "MX", name: "ouro.bot", content: "ouro-bot.mail.protection.outlook.com", prio: "0", ttl: "600" },
        ],
      })
    })

    const result = await runOuroCli(
      ["dns", "plan", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json", "--output", "artifacts/dns-plan.json"],
      makeCliDeps(homeDir, bundlesRoot, {
        fetchImpl: fetchMock as unknown as typeof fetch,
        getRepoCwd: () => repoRoot,
      }),
    )

    expect(result).toContain("dns plan for ouro.bot")
    expect(result).toContain("credential item: vault:Slugger:ops/registrars/porkbun/accounts/owner@example.test")
    expect(result).toContain("changes: 2")
    expect(result).toContain("secret values were not printed")
    const artifact = fs.readFileSync(outputPath, "utf-8")
    expect(artifact).toContain("mx1.ouro.bot")
    expect(artifact).not.toContain("porkbun-api-key")
    expect(artifact).not.toContain("porkbun-secret-key")

    mockVaultDeps.rawSecrets.set("Slugger:ops/registrars/porkbun/accounts/owner@example.test", JSON.stringify({
      secretFields: { apiKey: "porkbun-api-key" },
    }))
    await expect(runOuroCli(
      ["dns", "plan", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json"],
      makeCliDeps(homeDir, bundlesRoot, {
        fetchImpl: fetchMock as unknown as typeof fetch,
        getRepoCwd: () => repoRoot,
      }),
    )).rejects.toThrow("missing required secret field secretApiKey")

    mockVaultDeps.rawSecrets.set("Slugger:ops/registrars/porkbun/accounts/owner@example.test", "sk-made-up-key")
    await expect(runOuroCli(
      ["dns", "plan", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json"],
      makeCliDeps(homeDir, bundlesRoot, {
        fetchImpl: fetchMock as unknown as typeof fetch,
        getRepoCwd: () => repoRoot,
      }),
    )).rejects.toThrow(/^vault item ops\/registrars\/porkbun\/accounts\/owner@example\.test is not valid JSON$/)

    mockVaultDeps.rawSecrets.set("Slugger:ops/registrars/porkbun/accounts/owner@example.test", JSON.stringify({
      schemaVersion: 1,
      kind: "ops-credential/porkbun",
      account: "owner@example.test",
      apiKey: "legacy-porkbun-api-key",
      secretApiKey: "legacy-porkbun-secret-key",
    }))
    fetchMock.mockClear()
    fetchMock.mockImplementation(async (input: RequestInfo | URL, init?: RequestInit) => {
      expect(fetchRequestUrl(input)).toBe("https://api.porkbun.com/api/json/v3/dns/retrieve/ouro.bot")
      expect(fetchHeader(init, "X-API-Key")).toBe("legacy-porkbun-api-key")
      expect(fetchHeader(init, "X-Secret-API-Key")).toBe("legacy-porkbun-secret-key")
      return mockJsonResponse({ status: "SUCCESS", records: [] })
    })
    const legacyResult = await runOuroCli(
      ["dns", "plan", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json"],
      makeCliDeps(homeDir, bundlesRoot, {
        fetchImpl: fetchMock as unknown as typeof fetch,
        getRepoCwd: () => repoRoot,
      }),
    )
    expect(legacyResult).toContain("dns plan for ouro.bot")
  })

  it("dns workflow certificate retrieves and stores the TLS bundle without leaking secrets", async () => {
    emitTestEvent("provider cli dns workflow certificate")
    const bundlesRoot = makeTempDir("provider-cli-dns-certificate-bundles")
    const homeDir = makeTempDir("provider-cli-dns-certificate-home")
    const repoRoot = makeTempDir("provider-cli-dns-certificate-repo")
    writeAgentConfig(bundlesRoot, "Slugger")
    const bindingPath = path.join(repoRoot, "infra", "dns", "ouro.bot.binding.json")
    const outputPath = path.join(repoRoot, "artifacts", "dns-certificate.json")
    fs.mkdirSync(path.dirname(bindingPath), { recursive: true })
    fs.writeFileSync(bindingPath, `${JSON.stringify({
      workflow: "dns",
      domain: "ouro.bot",
      driver: "porkbun",
      credentialItem: "ops/registrars/porkbun/accounts/owner@example.test",
      resources: { records: [{ type: "TXT", name: "_acme-challenge.mx1" }] },
      desired: { records: [] },
      certificate: {
        host: "mx1.ouro.bot",
        source: "porkbun-ssl",
        storeItem: "runtime/mail/certificates/mx1.ouro.bot",
      },
    }, null, 2)}\n`, "utf-8")
    mockVaultDeps.rawSecrets.set("Slugger:ops/registrars/porkbun/accounts/owner@example.test", JSON.stringify({
      secretFields: {
        apiKey: "porkbun-api-key",
        secretApiKey: "porkbun-secret-key",
      },
    }))
    fetchMock.mockImplementation(async (input: RequestInfo | URL, init?: RequestInit) => {
      expect(fetchRequestUrl(input)).toBe("https://api.porkbun.com/api/json/v3/ssl/retrieve/ouro.bot")
      expect(init?.method).toBe("GET")
      expect(fetchHeader(init, "X-API-Key")).toBe("porkbun-api-key")
      expect(fetchHeader(init, "X-Secret-API-Key")).toBe("porkbun-secret-key")
      return mockJsonResponse({
        status: "SUCCESS",
        certificatechain: "-----BEGIN CERTIFICATE-----\npublic-chain\n-----END CERTIFICATE-----",
        publickey: "-----BEGIN CERTIFICATE-----\npublic-cert\n-----END CERTIFICATE-----",
        privatekey: "-----BEGIN PRIVATE KEY-----\nprivate-key\n-----END PRIVATE KEY-----",
      })
    })

    const result = await runOuroCli(
      ["dns", "certificate", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json", "--output", "artifacts/dns-certificate.json"],
      makeCliDeps(homeDir, bundlesRoot, {
        fetchImpl: fetchMock as unknown as typeof fetch,
        getRepoCwd: () => repoRoot,
      }),
    )

    expect(result).toContain("dns certificate for ouro.bot")
    expect(result).toContain("certificate item: vault:Slugger:runtime/mail/certificates/mx1.ouro.bot")
    expect(result).toContain("secret values were not printed")
    const stored = mockVaultDeps.storedItems.get("Slugger:runtime/mail/certificates/mx1.ouro.bot")
    expect(stored?.username).toBe("mx1.ouro.bot")
    expect(stored?.notes).toContain("workflow binding")
    const payload = JSON.parse(stored?.password ?? "{}") as {
      publicFields?: Record<string, string>
      secretFields?: Record<string, string>
    }
    expect(payload.publicFields).toEqual(expect.objectContaining({
      host: "mx1.ouro.bot",
      source: "porkbun-ssl",
      domain: "ouro.bot",
    }))
    expect(payload.secretFields).toEqual(expect.objectContaining({
      certificatechain: expect.stringContaining("public-chain"),
      publickey: expect.stringContaining("public-cert"),
      privatekey: expect.stringContaining("private-key"),
    }))
    const artifact = fs.readFileSync(outputPath, "utf-8")
    expect(artifact).toContain("public-cert")
    expect(artifact).not.toContain("private-key")
    expect(artifact).not.toContain("porkbun-secret-key")

    const noArtifactResult = await runOuroCli(
      ["dns", "certificate", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json"],
      makeCliDeps(homeDir, bundlesRoot, {
        fetchImpl: fetchMock as unknown as typeof fetch,
        getRepoCwd: () => repoRoot,
      }),
    )
    expect(noArtifactResult).toContain("artifact: not written")

    fs.writeFileSync(bindingPath, `${JSON.stringify({
      workflow: "dns",
      domain: "ouro.bot",
      driver: "porkbun",
      credentialItem: "ops/registrars/porkbun/accounts/owner@example.test",
      resources: { records: [{ type: "MX", name: "@" }] },
      desired: { records: [] },
    }, null, 2)}\n`, "utf-8")
    await expect(runOuroCli(
      ["dns", "certificate", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json"],
      makeCliDeps(homeDir, bundlesRoot, {
        fetchImpl: fetchMock as unknown as typeof fetch,
        getRepoCwd: () => repoRoot,
      }),
    )).rejects.toThrow("DNS workflow binding does not define a certificate")

    fs.writeFileSync(bindingPath, `${JSON.stringify({
      workflow: "dns",
      domain: "ouro.bot",
      driver: "porkbun",
      credentialItem: "ops/registrars/porkbun/accounts/owner@example.test",
      resources: { records: [{ type: "TXT", name: "_acme-challenge.mx1" }] },
      desired: { records: [] },
      certificate: {
        host: "mx1.ouro.bot",
        source: "acme-dns-01",
        storeItem: "runtime/mail/certificates/mx1.ouro.bot",
      },
    }, null, 2)}\n`, "utf-8")
    await expect(runOuroCli(
      ["dns", "certificate", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json"],
      makeCliDeps(homeDir, bundlesRoot, {
        fetchImpl: fetchMock as unknown as typeof fetch,
        getRepoCwd: () => repoRoot,
      }),
    )).rejects.toThrow("DNS workflow certificate source acme-dns-01 is not implemented")
  })

  it("dns workflow plan supports absolute paths and current-directory relative paths", async () => {
    emitTestEvent("provider cli dns workflow path resolution")
    const bundlesRoot = makeTempDir("provider-cli-dns-path-bundles")
    const homeDir = makeTempDir("provider-cli-dns-path-home")
    const repoRoot = makeTempDir("provider-cli-dns-path-repo")
    writeAgentConfig(bundlesRoot, "Slugger")
    const bindingPath = path.join(repoRoot, "infra", "dns", "ouro.bot.binding.json")
    const outputPath = path.join(repoRoot, "artifacts", "absolute-plan.json")
    fs.mkdirSync(path.dirname(bindingPath), { recursive: true })
    fs.writeFileSync(bindingPath, `${JSON.stringify({
      workflow: "dns",
      domain: "ouro.bot",
      driver: "porkbun",
      credentialItem: "ops/registrars/porkbun/accounts/owner@example.test",
      resources: { records: [{ type: "MX", name: "@" }] },
      desired: {
        records: [
          { type: "MX", name: "@", content: "mx1.ouro.bot", priority: 10, ttl: 600 },
        ],
      },
    }, null, 2)}\n`, "utf-8")
    mockVaultDeps.rawSecrets.set("Slugger:ops/registrars/porkbun/accounts/owner@example.test", JSON.stringify({
      secretFields: {
        apiKey: "porkbun-api-key",
        secretApiKey: "porkbun-secret-key",
      },
    }))
    fetchMock.mockImplementation(async (input: RequestInfo | URL) => {
      expect(fetchRequestUrl(input)).toBe("https://api.porkbun.com/api/json/v3/dns/retrieve/ouro.bot")
      return mockJsonResponse({
        status: "SUCCESS",
        records: [{ id: "mx-old", type: "MX", name: "@", content: "mx1.ouro.bot", priority: 10, ttl: 600 }],
      })
    })

    const absoluteResult = await runOuroCli(
      ["dns", "plan", "--agent", "Slugger", "--binding", bindingPath, "--output", outputPath],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(absoluteResult).toContain("changes: 0")
    expect(fs.readFileSync(outputPath, "utf-8")).not.toContain("porkbun-secret-key")

    const previousCwd = process.cwd()
    try {
      process.chdir(repoRoot)
      const relativeResult = await runOuroCli(
        ["dns", "verify", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json"],
        makeCliDeps(homeDir, bundlesRoot),
      )
      expect(relativeResult).toContain("dns verify for ouro.bot")
    } finally {
      process.chdir(previousCwd)
    }
  })

  it("dns workflow apply and rollback mutate only planned allowlisted records", async () => {
    emitTestEvent("provider cli dns workflow apply rollback")
    const bundlesRoot = makeTempDir("provider-cli-dns-apply-bundles")
    const homeDir = makeTempDir("provider-cli-dns-apply-home")
    const repoRoot = makeTempDir("provider-cli-dns-apply-repo")
    writeAgentConfig(bundlesRoot, "Slugger")
    const bindingPath = path.join(repoRoot, "infra", "dns", "ouro.bot.binding.json")
    const backupPath = path.join(repoRoot, "artifacts", "backup.json")
    fs.mkdirSync(path.dirname(bindingPath), { recursive: true })
    fs.mkdirSync(path.dirname(backupPath), { recursive: true })
    fs.writeFileSync(bindingPath, `${JSON.stringify({
      workflow: "dns",
      domain: "ouro.bot",
      driver: "porkbun",
      credentialItem: "ops/registrars/porkbun/accounts/owner@example.test",
      resources: { records: [{ type: "A", name: "mx1" }, { type: "MX", name: "@" }, { type: "TXT", name: "_dmarc" }] },
      desired: {
        records: [
          { type: "A", name: "mx1", content: "20.10.114.197", ttl: 600 },
          { type: "MX", name: "@", content: "mx1.ouro.bot", priority: 10, ttl: 600 },
          { type: "TXT", name: "_dmarc", content: "v=DMARC1; p=none", ttl: 600 },
        ],
      },
    }, null, 2)}\n`, "utf-8")
    fs.writeFileSync(backupPath, `${JSON.stringify({
      plan: {
        backup: {
          records: [
            { id: "mx-old", type: "MX", name: "@", content: "ouro-bot.mail.protection.outlook.com", priority: 0, ttl: 600 },
          ],
        },
      },
    })}\n`, "utf-8")
    mockVaultDeps.rawSecrets.set("Slugger:ops/registrars/porkbun/accounts/owner@example.test", JSON.stringify({
      secretFields: {
        apiKey: "porkbun-api-key",
        secretApiKey: "porkbun-secret-key",
      },
    }))
    let mode: "apply" | "rollback" = "apply"
    fetchMock.mockImplementation(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = fetchRequestUrl(input)
      if (url.endsWith("/dns/retrieve/ouro.bot")) {
        return mockJsonResponse({
          status: "SUCCESS",
          records: mode === "apply"
            ? [{ id: "mx-old", type: "MX", name: "@", content: "ouro-bot.mail.protection.outlook.com", priority: 0, ttl: 600 }]
            : [
                { id: "mx1-a", type: "A", name: "mx1", content: "20.10.114.197", ttl: 600 },
                { id: "mx-new", type: "MX", name: "@", content: "mx1.ouro.bot", priority: 10, ttl: 600 },
                { id: "dmarc", type: "TXT", name: "_dmarc", content: "v=DMARC1; p=none", ttl: 600 },
                { id: "www", type: "A", name: "www", content: "203.0.113.12", ttl: 600 },
              ],
        })
      }
      expect(init?.method).toBe("POST")
      expect(fetchHeader(init, "X-API-Key")).toBe("porkbun-api-key")
      expect(fetchHeader(init, "X-Secret-API-Key")).toBe("porkbun-secret-key")
      expect(String(init?.body ?? "")).not.toContain("porkbun-api-key")
      return mockJsonResponse(url.includes("/dns/create/") ? { status: "SUCCESS", id: "created" } : { status: "SUCCESS" })
    })
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      fetchImpl: fetchMock as unknown as typeof fetch,
      getRepoCwd: () => repoRoot,
    })

    const applied = await runOuroCli(
      ["dns", "apply", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json", "--yes"],
      deps,
    )
    expect(applied).toContain("applied: 3")
    expect(fetchMock.mock.calls.map(([input]) => fetchRequestUrl(input))).toEqual([
      "https://api.porkbun.com/api/json/v3/dns/retrieve/ouro.bot",
      "https://api.porkbun.com/api/json/v3/dns/create/ouro.bot",
      "https://api.porkbun.com/api/json/v3/dns/edit/ouro.bot/mx-old",
      "https://api.porkbun.com/api/json/v3/dns/create/ouro.bot",
    ])

    mode = "rollback"
    fetchMock.mockClear()
    const rolledBack = await runOuroCli(
      ["dns", "rollback", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json", "--backup", "artifacts/backup.json", "--yes"],
      deps,
    )
    expect(rolledBack).toContain("applied: 3")
    expect(fetchMock.mock.calls.map(([input]) => fetchRequestUrl(input))).toEqual([
      "https://api.porkbun.com/api/json/v3/dns/retrieve/ouro.bot",
      "https://api.porkbun.com/api/json/v3/dns/edit/ouro.bot/mx-new",
      "https://api.porkbun.com/api/json/v3/dns/delete/ouro.bot/mx1-a",
      "https://api.porkbun.com/api/json/v3/dns/delete/ouro.bot/dmarc",
    ])

    fs.writeFileSync(backupPath, "{\"not\":\"a backup\"}\n", "utf-8")
    await expect(runOuroCli(
      ["dns", "rollback", "--agent", "Slugger", "--binding", "infra/dns/ouro.bot.binding.json", "--backup", "artifacts/backup.json", "--yes"],
      deps,
    )).rejects.toThrow("dns rollback backup does not contain records")
  })

  it("connects Perplexity through a discoverable hidden-prompt flow", async () => {
    emitTestEvent("provider cli connect perplexity")
    const bundlesRoot = makeTempDir("provider-cli-connect-perplexity-bundles")
    const homeDir = makeTempDir("provider-cli-connect-perplexity-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const sentCommands: unknown[] = []
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        sentCommands.push(command)
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") return { ok: true, data: daemonStatusData("Slugger", "running") }
        return { ok: true }
      },
      promptSecret: async (question) => {
        expect(question).toBe("Perplexity API key: ")
        return "pplx-secret"
      },
    })
    const result = await runOuroCli(["connect", "perplexity", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("Perplexity connected for Slugger")
    expect(result).toContain("Perplexity search")
    expect(result).toContain("runtime/config")
    expect(result).toContain("running agent: restarted Slugger and the daemon reports it running")
    expect(result).toContain("secret was not printed")
    expect(result).not.toContain("pplx-secret")
    expect(output).toContain("Connect Perplexity for Slugger")
    expect(output).toContain("The API key stays hidden while you type.")
    expect(output).toContain("... saving Perplexity search")
    expect(output).toContain("... verifying Perplexity search")
    expect(output).toContain("checking existing runtime config")
    expect(output).toContain("storing integrations.perplexityApiKey")
    expect(output).toContain("✓ saving Perplexity search")
    expect(output).toContain("✓ verifying Perplexity search")
    expect(output).toContain("... applying change to running Slugger")
    expect(output).toContain("checking whether Ouro is already running")
    expect(output).toContain("asking Ouro to reload Slugger")
    expect(output).toContain("- daemon reports Slugger/private-runtime running")
    expect(output).not.toContain("pplx-secret")
    expect(sentCommands).toContainEqual({ kind: "agent.restart", agent: "Slugger" })
    expect(sentCommands).not.toContainEqual({ kind: "agent.restart", agent: "Slugger", skipConfigCheck: true })

    const stored = readRuntimeSecret("Slugger")
    expect(stored.config).toMatchObject({
      integrations: {
        perplexityApiKey: "pplx-secret",
      },
    })
  })

  it("renders a richer TTY onboarding board for Perplexity", async () => {
    emitTestEvent("provider cli connect perplexity tty board")
    const bundlesRoot = makeTempDir("provider-cli-connect-perplexity-tty-bundles")
    const homeDir = makeTempDir("provider-cli-connect-perplexity-tty-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      isTTY: true,
      stdoutColumns: 90,
      promptSecret: async () => "pplx-secret",
    })
    await runOuroCli(["connect", "perplexity", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(output).toContain("Connect Perplexity")
    expect(output).toContain("Unlocks")
    expect(output).toContain("What you need")
    expect(output).toContain("Where it lives")
    expect(output).toContain("Portable web search inside Ouro")
  })

  it("renders a shared TTY completion board for Perplexity", async () => {
    emitTestEvent("provider cli connect perplexity tty completion")
    const bundlesRoot = makeTempDir("provider-cli-connect-perplexity-tty-complete-bundles")
    const homeDir = makeTempDir("provider-cli-connect-perplexity-tty-complete-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const result = await runOuroCli(["connect", "perplexity", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      isTTY: true,
      stdoutColumns: 88,
      promptSecret: async () => "pplx-secret",
    }))

    expect(result).toContain("Capability connected")
    expect(result).toContain("Perplexity search is ready to travel with Slugger.")
    expect(result).toContain("What changed")
    expect(result).toContain("Next moves")
  })

  it("connect Perplexity keeps progress visible when the vault write path fails", async () => {
    emitTestEvent("provider cli connect perplexity failure")
    const bundlesRoot = makeTempDir("provider-cli-connect-perplexity-failure-bundles")
    const homeDir = makeTempDir("provider-cli-connect-perplexity-failure-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/config", "{not-json")
    resetRuntimeCredentialConfigCache()

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async (question) => {
        expect(question).toBe("Perplexity API key: ")
        return "pplx-secret"
      },
    })

    await expect(runOuroCli(["connect", "perplexity", "--agent", "Slugger"], deps))
      .rejects.toThrow("cannot read existing runtime credentials")

    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")
    expect(output).toContain("Connect Perplexity for Slugger")
    expect(output).toContain("... saving Perplexity search")
    expect(output).toContain("checking existing runtime config")
    expect(output).not.toContain("✓ saving Perplexity search")
    expect(output).not.toContain("pplx-secret")
  })

  it("connects BlueBubbles as a current-machine attachment", async () => {
    emitTestEvent("provider cli connect bluebubbles")
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        cli: { enabled: false },
        teams: { enabled: true },
        bluebubbles: { enabled: false, preserved: "yes" },
      }
    })
    writeMachineIdentity(homeDir, "machine_bb")

    const answers = [
      "http://127.0.0.1:1234",
      "18888",
      "/bb-webhook",
      "12000",
      "+1 415 555 0000, slugger@ouro.bot",
      "clawdbot",
    ]
    const setupBlueBubblesHost = vi.fn().mockResolvedValue({
      summary: `human-required: run helper\ncollect: ouro bluebubbles host collect --request-id 502-${"ab".repeat(32)}`,
      bridgeUsername: "clawdbot",
      bridgeUid: 502,
      bridgeHomeDir: "/Users/clawdbot",
    })
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      reconcileBlueBubblesWebhook: undefined,
      fetchImpl: vi.fn() as unknown as typeof fetch,
      promptInput: async (question) => {
        expect(question).not.toContain("password")
        return answers.shift() ?? ""
      },
      promptSecret: async (question) => {
        expect(question).toBe("BlueBubbles app password: ")
        return "bb-password"
      },
      ...({ setupBlueBubblesHost } as unknown as Partial<OuroCliDeps>),
    })
    const result = await runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("BlueBubbles attached for Slugger on this machine")
    expect(result).toContain("runtime/machines/machine_bb/config")
    expect(result).toContain("secret was not printed")
    expect(result).not.toContain("bb-password")
    expect(result).toContain("human-required: run helper")
    expect(result).toContain("webhook saved-but-incomplete: the local BlueBubbles listener is not ready")
    expect(result).not.toContain("point BlueBubbles")
    expect(output).toContain("Connect BlueBubbles for Slugger")
    expect(output).toContain("This is a local attachment for this machine.")
    expect(output).toContain("... saving BlueBubbles attachment")
    expect(output).toContain("storing local machine config")
    expect(output).toContain("✓ saving BlueBubbles attachment")
    expect(output).not.toContain("bb-password")

    const stored = readRuntimeSecret("Slugger", "runtime/machines/machine_bb/config")
    expect(stored.config).toMatchObject({
      bluebubbles: {
        serverUrl: "http://127.0.0.1:1234",
        password: "bb-password",
        ownHandles: ["+1 415 555 0000", "slugger@ouro.bot"],
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/bb-webhook",
        requestTimeoutMs: 12000,
        bridgeUsername: "clawdbot",
        bridgeUid: 502,
        bridgeHomeDir: "/Users/clawdbot",
      },
    })
    expect(setupBlueBubblesHost).toHaveBeenCalledWith({ bridgeUsername: "clawdbot" })

    const agentJson = JSON.parse(fs.readFileSync(path.join(agentRoot(bundlesRoot, "Slugger"), "agent.json"), "utf-8")) as {
      senses?: { bluebubbles?: { enabled?: boolean; preserved?: string } }
    }
    expect(agentJson.senses?.bluebubbles?.enabled).toBe(true)
    expect(agentJson.senses?.bluebubbles?.preserved).toBe("yes")
    expect((agentJson.senses?.bluebubbles as { hostUsername?: string } | undefined)?.hostUsername).toBe("clawdbot")
  })

  for (const [label, declaredHost, typedHost, expected] of [
    ["a typed account that differs from the declared host", "clawdbot", "owner", 'BlueBubbles host setup refused for macOS account "owner"'],
    ["a blank account with no declared host", undefined, "", "BlueBubbles host account cannot be blank"],
  ] as const) {
    it(`refuses BlueBubbles setup for ${label} before touching the host`, async () => {
      emitTestEvent("provider cli connect bluebubbles host account refusal")
      const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-refusal-bundles")
      const homeDir = makeTempDir("provider-cli-connect-bluebubbles-refusal-home")
      writeAgentConfig(bundlesRoot, "Slugger")
      if (declaredHost) {
        updateAgentConfig(bundlesRoot, "Slugger", (config) => {
          config.senses = { bluebubbles: { enabled: false, hostUsername: declaredHost } }
        })
      }
      writeMachineIdentity(homeDir, "machine_bb_refusal")
      const answers = ["http://127.0.0.1:1234", "", "", "", "", typedHost]
      const prompts: string[] = []
      const setupBlueBubblesHost = vi.fn()
      const deps = makeCliDeps(homeDir, bundlesRoot, {
        now: () => Date.parse(NOW),
        promptInput: async (question) => {
          prompts.push(question)
          return answers.shift() ?? ""
        },
        promptSecret: async () => "bb-password",
        ...({ setupBlueBubblesHost } as unknown as Partial<OuroCliDeps>),
      })

      await expect(runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], deps)).rejects.toThrow(expected)
      expect(setupBlueBubblesHost).not.toHaveBeenCalled()
      expect(prompts.at(-1)).toBe(declaredHost
        ? `BlueBubbles macOS account username [${declaredHost}]: `
        : "macOS account signed in to Slugger's own Apple ID (BlueBubbles host): ")
    })
  }

  for (const [label, senses, expectedBlueBubbles] of [
    ["an existing BlueBubbles entry", { bluebubbles: { enabled: false, preserved: "yes" } }, { enabled: false, preserved: "yes", hostUsername: "clawdbot" }],
    ["no BlueBubbles entry", { cli: { enabled: true } }, { enabled: false, hostUsername: "clawdbot" }],
  ] as const) {
    it(`records the host account before host setup runs, even when setup fails (${label})`, async () => {
      emitTestEvent("provider cli connect bluebubbles declares host first")
      const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-declare-bundles")
      const homeDir = makeTempDir("provider-cli-connect-bluebubbles-declare-home")
      writeAgentConfig(bundlesRoot, "Slugger")
      updateAgentConfig(bundlesRoot, "Slugger", (config) => {
        config.senses = senses as never
      })
      writeMachineIdentity(homeDir, "machine_bb_declare")
      const answers = ["http://127.0.0.1:1234", "", "", "", "", "clawdbot"]
      const configPath = path.join(agentRoot(bundlesRoot, "Slugger"), "agent.json")
      let declaredAtSetup: unknown
      const setupBlueBubblesHost = vi.fn(async () => {
        declaredAtSetup = (JSON.parse(fs.readFileSync(configPath, "utf-8")) as { senses: { bluebubbles: unknown } }).senses.bluebubbles
        throw new Error("helper unavailable")
      })
      const deps = makeCliDeps(homeDir, bundlesRoot, {
        now: () => Date.parse(NOW),
        promptInput: async () => answers.shift() ?? "",
        promptSecret: async () => "bb-password",
        ...({ setupBlueBubblesHost } as unknown as Partial<OuroCliDeps>),
      })

      await expect(runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], deps)).rejects.toThrow("helper unavailable")
      expect(declaredAtSetup).toEqual(expectedBlueBubbles)
    })
  }

  it("accepts the declared BlueBubbles host account when the prompt is left blank", async () => {
    emitTestEvent("provider cli connect bluebubbles declared host default")
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-declared-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-declared-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = { bluebubbles: { enabled: false, hostUsername: "clawdbot" } }
    })
    writeMachineIdentity(homeDir, "machine_bb_declared")
    const answers = ["http://127.0.0.1:1234", "", "", "", "", ""]
    const setupBlueBubblesHost = vi.fn().mockResolvedValue({
      summary: "host: test",
      bridgeUsername: "clawdbot",
      bridgeUid: 502,
      bridgeHomeDir: "/Users/clawdbot",
    })
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "bb-password",
      ...({ setupBlueBubblesHost } as unknown as Partial<OuroCliDeps>),
    })

    await runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], deps)
    expect(setupBlueBubblesHost).toHaveBeenCalledWith({ bridgeUsername: "clawdbot" })
  })

  it("restarts a running daemon after connecting BlueBubbles so the local sense starts immediately", async () => {
    emitTestEvent("provider cli connect bluebubbles applies running daemon")
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-daemon-restart-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-daemon-restart-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeMachineIdentity(homeDir, "machine_bb_live")

    const answers = [
      "http://127.0.0.1:1234",
      "18888",
      "/bb-webhook",
      "12000",
      "",
      "clawdbot",
    ]
    let nowMs = Date.parse(NOW)
    const cleanupStaleSocket = vi.fn()
    const startDaemonProcess = vi.fn(async () => ({ pid: 42 }))
    const sentCommands: string[] = []
    const reconcileBlueBubblesWebhook = vi.fn().mockResolvedValue({
      ok: true,
      state: "exact",
      changed: true,
      ownedCount: 1,
      exactCount: 1,
      detail: "one exact Ouro-owned BlueBubbles webhook is registered",
    })
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => nowMs,
      sleep: async (ms) => { nowMs += ms },
      startupPollIntervalMs: 1,
      startupTimeoutMs: 50,
      checkSocketAlive: async () => true,
      cleanupStaleSocket,
      startDaemonProcess,
      sendCommand: async (_socketPath, command) => {
        sentCommands.push(command.kind)
        if (command.kind === "daemon.stop") return { ok: true, message: "daemon stopped" }
        if (command.kind === "daemon.status") {
          return {
            ok: true,
            data: {
              overview: { daemon: "running", health: "ok", workerCount: 1, senseCount: 1 },
              workers: [{
                agent: "Slugger",
                worker: "private-runtime",
                status: "running",
                pid: 42,
                restartCount: 0,
                startedAt: new Date(nowMs - 10_000).toISOString(),
                lastExitCode: null,
                lastSignal: null,
                errorReason: null,
                fixHint: null,
              }],
              senses: [{
                agent: "Slugger",
                sense: "bluebubbles",
                label: "BlueBubbles",
                enabled: true,
                status: "running",
                detail: ":18888 /bb-webhook",
              }],
              sync: [],
              agents: [{ name: "Slugger", enabled: true }],
              providers: [],
            },
          }
        }
        return { ok: true }
      },
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "bb-password",
      ...({ reconcileBlueBubblesWebhook } as unknown as Partial<OuroCliDeps>),
    })

    const result = await runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], deps)

    expect(result).toContain("runtime: restarted Ouro; BlueBubbles is loaded for Slugger")
    expect(sentCommands).toContain("daemon.stop")
    expect(sentCommands).toContain("daemon.status")
    expect(cleanupStaleSocket).toHaveBeenCalledWith("/tmp/test-socket")
    expect(startDaemonProcess).toHaveBeenCalledWith("/tmp/test-socket")
    expect(reconcileBlueBubblesWebhook).toHaveBeenCalledWith(expect.objectContaining({
      serverUrl: "http://127.0.0.1:1234",
      password: "bb-password",
      callbackPort: 18888,
      callbackPath: "/bb-webhook",
      agentName: "Slugger",
      machineId: "machine_bb_live",
      requestTimeoutMs: 12000,
      listenerReady: true,
      hostUsername: "clawdbot",
    }))
    expect(result).toContain("webhook: one exact Ouro-owned BlueBubbles webhook is registered")
  })

  it("keeps BlueBubbles setup successful when live daemon apply cannot inspect the socket", async () => {
    emitTestEvent("provider cli connect bluebubbles daemon apply socket inspection failure")
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-daemon-apply-failure-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-daemon-apply-failure-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeMachineIdentity(homeDir, "machine_bb_socket_fail")

    const answers = [
      "http://127.0.0.1:1234",
      "18888",
      "/bb-webhook",
      "12000",
      "",
      "clawdbot",
    ]
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      checkSocketAlive: async () => {
        throw "socket unavailable"
      },
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "bb-password",
    })

    const result = await runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], deps)

    expect(result).toContain("BlueBubbles attached for Slugger on this machine")
    expect(result).toContain("runtime: daemon restart skipped: socket unavailable")
  })

  it("keeps BlueBubbles setup successful when socket inspection throws an Error", async () => {
    emitTestEvent("provider cli connect bluebubbles daemon apply socket inspection error")
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-daemon-apply-error-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-daemon-apply-error-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeMachineIdentity(homeDir, "machine_bb_socket_error")

    const answers = [
      "http://127.0.0.1:1234",
      "18888",
      "/bb-webhook",
      "12000",
      "",
      "clawdbot",
    ]
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      checkSocketAlive: async () => {
        throw new Error("socket probe blew up")
      },
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "bb-password",
    })

    const result = await runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], deps)

    expect(result).toContain("BlueBubbles attached for Slugger on this machine")
    expect(result).toContain("runtime: daemon restart skipped: socket probe blew up")
  })

  it.each([
    [{ ok: false, error: "stop refused" }, "stop refused"],
    [{ ok: false, message: "stop returned a message" }, "stop returned a message"],
    [{ ok: false }, "unknown daemon error"],
  ])("keeps BlueBubbles setup successful when daemon stop does not accept the restart (%s)", async (stopResponse, expectedReason) => {
    emitTestEvent(`provider cli connect bluebubbles daemon stop fallback ${expectedReason}`)
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-daemon-stop-fallback-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-daemon-stop-fallback-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeMachineIdentity(homeDir, "machine_bb_stop_fallback")

    const answers = [
      "http://127.0.0.1:1234",
      "18888",
      "/bb-webhook",
      "12000",
      "",
      "clawdbot",
    ]
    const startDaemonProcess = vi.fn(async () => ({ pid: 42 }))
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      checkSocketAlive: async () => true,
      startDaemonProcess,
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "daemon.stop") return stopResponse as any
        return { ok: true }
      },
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "bb-password",
    })

    const result = await runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], deps)

    expect(result).toContain("BlueBubbles attached for Slugger on this machine")
    expect(result).toContain(`runtime: daemon restart skipped: ${expectedReason}`)
    expect(startDaemonProcess).not.toHaveBeenCalled()
  })

  it("keeps BlueBubbles setup successful when daemon restart begins but startup fails", async () => {
    emitTestEvent("provider cli connect bluebubbles daemon restart startup failure")
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-daemon-startup-failure-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-daemon-startup-failure-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeMachineIdentity(homeDir, "machine_bb_startup_failure")

    const answers = [
      "http://127.0.0.1:1234",
      "18888",
      "/bb-webhook",
      "12000",
      "",
      "clawdbot",
    ]
    let nowMs = Date.parse(NOW)
    let socketChecks = 0
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => nowMs,
      sleep: async (ms) => { nowMs += ms },
      startupPollIntervalMs: 1,
      startupTimeoutMs: 3,
      startupRetryLimit: 0,
      checkSocketAlive: async () => {
        socketChecks += 1
        return socketChecks === 1
      },
      startDaemonProcess: async () => ({ pid: 42 }),
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "daemon.stop") return { ok: true, message: "daemon stopped" }
        return { ok: true }
      },
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "bb-password",
    })

    const result = await runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], deps)

    expect(result).toContain("BlueBubbles attached for Slugger on this machine")
    expect(result).toContain("runtime: daemon restart requested, but startup failed:")
    expect(result).toContain("new background service did not answer")
  })

  it("renders a richer TTY onboarding board and shared completion board for BlueBubbles", async () => {
    emitTestEvent("provider cli connect bluebubbles tty boards")
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-tty-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-tty-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeMachineIdentity(homeDir, "machine_bb_tty")

    const answers = [
      "http://127.0.0.1:1234",
      "18888",
      "/bb-webhook",
      "12000",
      "",
      "clawdbot",
    ]
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      isTTY: true,
      stdoutColumns: 88,
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "bb-password",
    })
    const result = await runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(output).toContain("Connect BlueBubbles")
    expect(output).toContain("Unlocks")
    expect(output).toContain("What you need")
    expect(output).toContain("Where it lives")
    expect(result).toContain("Capability connected")
    expect(result).toContain("BlueBubbles is attached on this machine for Slugger.")
    expect(result).toContain("What changed")
    expect(result).toContain("Next moves")
  })

  it("guards connect flows that cannot persist credentials", async () => {
    emitTestEvent("provider cli connect guardrails")
    const bundlesRoot = makeTempDir("provider-cli-connect-guards-bundles")
    const homeDir = makeTempDir("provider-cli-connect-guards-home")

    await expect(runOuroCli(
      ["connect", "perplexity", "--agent", "SerpentGuide"],
      makeCliDeps(homeDir, bundlesRoot, { promptSecret: async () => "pplx-secret" }),
    )).rejects.toThrow("SerpentGuide has no persistent runtime credentials")

    await expect(runOuroCli(
      ["connect", "bluebubbles", "--agent", "SerpentGuide"],
      makeCliDeps(homeDir, bundlesRoot, {
        promptInput: async () => "http://127.0.0.1:1234",
        promptSecret: async () => "bb-password",
      }),
    )).rejects.toThrow("SerpentGuide has no persistent runtime credentials")

    await expect(runOuroCli(
      ["connect", "teams", "--agent", "SerpentGuide"],
      makeCliDeps(homeDir, bundlesRoot, {
        promptInput: async () => "teams-client-id",
        promptSecret: async () => "teams-secret",
      }),
    )).rejects.toThrow("SerpentGuide has no persistent runtime credentials")

    await expect(runOuroCli(
      ["connect", "embeddings", "--agent", "SerpentGuide"],
      makeCliDeps(homeDir, bundlesRoot, {
        promptSecret: async () => "embed-secret",
      }),
    )).rejects.toThrow("SerpentGuide has no persistent runtime credentials")
  })

  it("requires an interactive terminal for direct connect flows that need hidden input", async () => {
    emitTestEvent("provider cli connect requires interactive terminal")
    const bundlesRoot = makeTempDir("provider-cli-connect-interactive-guards-bundles")
    const homeDir = makeTempDir("provider-cli-connect-interactive-guards-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli(
      ["connect", "perplexity", "--agent", "Slugger"],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toThrow("Perplexity API key entry requires an interactive terminal")

    await expect(runOuroCli(
      ["connect", "bluebubbles", "--agent", "Slugger"],
      makeCliDeps(homeDir, bundlesRoot, { promptSecret: async () => "bb-password" }),
    )).rejects.toThrow("BlueBubbles setup requires an interactive terminal")
    await expect(runOuroCli(
      ["connect", "bluebubbles", "--agent", "Slugger"],
      makeCliDeps(homeDir, bundlesRoot, { promptSecret: async () => "bb-password" }),
    )).rejects.toMatchObject({ code: "needs-terminal" })
  })

  it("rejects blank Perplexity API keys", async () => {
    emitTestEvent("provider cli connect perplexity blank key")
    const bundlesRoot = makeTempDir("provider-cli-connect-perplexity-blank-bundles")
    const homeDir = makeTempDir("provider-cli-connect-perplexity-blank-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli(["connect", "perplexity", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "   ",
    }))).rejects.toThrow("Perplexity API key cannot be blank")
  })

  it("rejects blank OpenAI embeddings API keys", async () => {
    emitTestEvent("provider cli connect embeddings blank key")
    const bundlesRoot = makeTempDir("provider-cli-connect-embeddings-blank-bundles")
    const homeDir = makeTempDir("provider-cli-connect-embeddings-blank-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli(["connect", "embeddings", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptSecret: async () => "   ",
    }))).rejects.toThrow("OpenAI embeddings API key cannot be blank")
  })

  it("validates BlueBubbles port and timeout prompts before storing the attachment", async () => {
    emitTestEvent("provider cli connect bluebubbles prompt validation")
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-validation-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-validation-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeMachineIdentity(homeDir, "machine_bb")

    await expect(runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => "   ",
      promptSecret: async () => "bb-password",
    }))).rejects.toThrow("BlueBubbles server URL cannot be blank")

    await expect(runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => question.includes("server URL") ? "http://127.0.0.1:1234" : "70000",
      promptSecret: async () => "bb-password",
    }))).rejects.toThrow("BlueBubbles webhook port must be an integer between 1 and 65535")

    const timeoutAnswers = [
      "http://127.0.0.1:1234",
      "",
      "",
      "0",
    ]
    await expect(runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => timeoutAnswers.shift() ?? "",
      promptSecret: async () => "bb-password",
    }))).rejects.toThrow("BlueBubbles request timeout must be a positive integer")

    await expect(runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => question.includes("server URL") ? "http://127.0.0.1:1234" : "",
      promptSecret: async () => "",
    }))).rejects.toThrow("BlueBubbles app password cannot be blank")
  })

  it("stops BlueBubbles setup before overwriting an unreadable machine runtime item", async () => {
    emitTestEvent("provider cli connect bluebubbles unreadable machine item")
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-unreadable-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-unreadable-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeMachineIdentity(homeDir, "machine_bb")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/machines/machine_bb/config", JSON.stringify({ bad: true }))
    resetRuntimeCredentialConfigCache()

    const answers = [
      "http://127.0.0.1:1234",
      "",
      "bb-webhook",
      "",
      "",
      "clawdbot",
    ]
    await expect(runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "bb-password",
    }))).rejects.toThrow("cannot read existing machine runtime credentials")
  })

  it("preserves existing BlueBubbles machine runtime fields while attaching this machine", async () => {
    emitTestEvent("provider cli connect bluebubbles preserves machine item")
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-preserve-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-preserve-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeMachineIdentity(homeDir, "machine_bb")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/machines/machine_bb/config", runtimeConfigSecret({
      localTool: { token: "keep-me" },
      a2a: { identity: { ed25519Seed: "keep-a2a-seed" } },
      voice: {
        whisperCliPath: "/opt/homebrew/bin/whisper-cli",
        whisperModelPath: "/models/ggml-base.en.bin",
      },
    }))
    resetRuntimeCredentialConfigCache()

    const answers = [
      "http://127.0.0.1:1234",
      "",
      "bb-webhook",
      "",
      "",
      "clawdbot",
    ]
    const result = await runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "bb-password",
    }))

    expect(result).toContain("BlueBubbles attached for Slugger on this machine")
    const stored = readRuntimeSecret("Slugger", "runtime/machines/machine_bb/config")
    expect(stored.config).toMatchObject({
      localTool: { token: "keep-me" },
      a2a: { identity: { ed25519Seed: "keep-a2a-seed" } },
      voice: {
        whisperCliPath: "/opt/homebrew/bin/whisper-cli",
        whisperModelPath: "/models/ggml-base.en.bin",
      },
      bluebubbles: { serverUrl: "http://127.0.0.1:1234", password: "bb-password" },
      bluebubblesChannel: { webhookPath: "/bb-webhook" },
    })
  })

  it("keeps BlueBubbles setup successful but reports bundle sync failure when sync is enabled without git", async () => {
    emitTestEvent("provider cli connect bluebubbles sync failure")
    const bundlesRoot = makeTempDir("provider-cli-connect-bluebubbles-sync-failure-bundles")
    const homeDir = makeTempDir("provider-cli-connect-bluebubbles-sync-failure-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.sync = { enabled: true, remote: "origin" }
    })
    writeMachineIdentity(homeDir, "machine_bb")

    const answers = [
      "http://127.0.0.1:1234",
      "",
      "",
      "",
      "",
      "clawdbot",
    ]
    const result = await runOuroCli(["connect", "bluebubbles", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "bb-password",
    }))

    expect(result).toContain("BlueBubbles attached for Slugger on this machine")
    expect(result).toContain("bundle sync: could not push bundle changes")
    expect(result).toContain("not a git repo")
    expect(readAgentConfig(bundlesRoot, "Slugger").senses).toMatchObject({
      bluebubbles: { enabled: true },
    })
  })

  it("renders a compact connect menu and dispatches the selected onboarding path", async () => {
    emitTestEvent("provider cli connect menu")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const prompts: string[] = []
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async (question) => {
        prompts.push(question)
        return "2"
      },
      promptSecret: async () => "pplx-secret",
    })
    const result = await runOuroCli(["connect", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")
    const prompt = joinedPrompt(prompts)

    expect(prompt).toContain("Connect Slugger")
    expect(prompt).toContain("Recommended next step")
    expect(prompt).toContain("Providers")
    expect(prompt).toContain("Portable")
    expect(prompt).toContain("This machine")
    expect(output).toContain("... checking current connections")
    expect(output).toContain("checking selected providers")
    expect(output).toContain("loading portable settings")
    expect(output).toContain("loading this machine's settings")
    expect(prompt).toContain("Providers")
    expect(prompt).toContain("Perplexity search")
    expect(prompt).toContain("Embeddings")
    expect(prompt).toContain("Teams")
    expect(prompt).toContain("BlueBubbles iMessage")
    expect(result).toContain("Perplexity connected for Slugger")
  })

  it("runs the shared live provider verification path before rendering the root connect bay", async () => {
    emitTestEvent("provider cli connect menu live verification")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-live-verification-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-live-verification-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "openai-codex",
          model: "gpt-5.4",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeProviderCredentialPool(homeDir, credentialPool({
      providers: {
        ...credentialPool().providers,
        "openai-codex": {
          provider: "openai-codex",
          revision: "cred_openai_connect_live",
          updatedAt: NOW,
          credentials: { oauthAccessToken: "openai-secret" },
          config: {},
          provenance: {
            source: "auth-flow",
            updatedAt: NOW,
          },
        },
      },
    }))
    mockPingProvider.mockImplementation(async (provider, _config, options) => {
      const maxAttempts = options?.attemptPolicy?.maxAttempts ?? 3
      await options?.onAttemptStart?.(1, maxAttempts)
      if (provider === "openai-codex") return { ok: true, message: "ok", attempts: [1] }
      if (provider === "minimax") return { ok: true, message: "ok", attempts: [1] }
      throw new Error(`unexpected provider ${provider}`)
    })

    const prompts: string[] = []
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    })
    const result = await runOuroCli(["connect", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")
    const prompt = joinedPrompt(prompts)

    expect(result).toBe("connect cancelled.")
    expect(output).toContain("checking selected providers")
    expect(output).toContain("Slugger: opening saved provider credentials in the vault")
    expect(output).toContain("checking openai-codex / gpt-5.4")
    expect(output).toContain("checking minimax / MiniMax-M2.5")
    expect(output).not.toContain("attempt 1 of 3")
    expectConnectStatus(prompt, 1, "Providers", "ready")
    expect(mockPingProvider).toHaveBeenCalledTimes(2)
    expect(mockPingProvider).toHaveBeenNthCalledWith(1, "openai-codex", { oauthAccessToken: "openai-secret" }, expect.objectContaining({
      model: "gpt-5.4",
      attemptPolicy: { maxAttempts: 1, baseDelayMs: 0, backoffMultiplier: 2 },
      timeoutMs: 5_000,
    }))
    expect(mockPingProvider).toHaveBeenNthCalledWith(2, "minimax", { apiKey: "minimax-secret" }, expect.objectContaining({
      model: "MiniMax-M2.5",
      attemptPolicy: { maxAttempts: 1, baseDelayMs: 0, backoffMultiplier: 2 },
      timeoutMs: 5_000,
    }))
  })

  it("renders failed live provider checks as attention instead of auth gaps in the root connect bay", async () => {
    emitTestEvent("provider cli connect menu live verification failed")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-live-verification-failed-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-live-verification-failed-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "openai-codex",
          model: "gpt-5.4",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeProviderCredentialPool(homeDir, credentialPool({
      providers: {
        ...credentialPool().providers,
        "openai-codex": {
          provider: "openai-codex",
          revision: "cred_openai_connect_failed",
          updatedAt: NOW,
          credentials: { oauthAccessToken: "openai-secret" },
          config: {},
          provenance: {
            source: "auth-flow",
            updatedAt: NOW,
          },
        },
      },
    }))
    mockPingProvider.mockImplementation(async (provider, _config, options) => {
      await options?.onAttemptStart?.(1, options?.attemptPolicy?.maxAttempts ?? 3)
      if (provider === "openai-codex") return { ok: false, message: "400 status code (no body)", attempts: [1] }
      if (provider === "minimax") return { ok: true, message: "ok", attempts: [1] }
      throw new Error(`unexpected provider ${provider}`)
    })

    const prompts: string[] = []
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    })
    const result = await runOuroCli(["connect", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")
    const prompt = joinedPrompt(prompts)

    expect(result).toBe("connect cancelled.")
    expect(output).toContain("checking openai-codex / gpt-5.4")
    expect(output).toContain("✓ checking current connections — checked")
    expect(output).not.toContain("✓ checking current connections — ready")
    expectConnectStatus(prompt, 1, "Providers", "needs attention")
    expect(prompt).toContain("openai-codex / gpt-5.4")
    expect(prompt).toContain("failed live check: 400 status code (no body)")
    expect(prompt).not.toContain("Providers - needs credentials")
  })

  it("does not overwrite saved provider readiness when the root connect bay quick check fails", async () => {
    emitTestEvent("provider cli connect menu quick failure keeps saved readiness")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-quick-failure-readiness-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-quick-failure-readiness-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "openai-codex",
          model: "gpt-5.4",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {
        outward: {
          status: "ready",
          provider: "openai-codex",
          model: "gpt-5.4",
          checkedAt: NOW,
          credentialRevision: "cred_openai_connect_saved",
        },
        inner: {
          status: "ready",
          provider: "minimax",
          model: "MiniMax-M2.5",
          checkedAt: NOW,
          credentialRevision: "cred_minimax_1",
        },
      },
    }))
    writeProviderCredentialPool(homeDir, credentialPool({
      providers: {
        ...credentialPool().providers,
        "openai-codex": {
          provider: "openai-codex",
          revision: "cred_openai_connect_saved",
          updatedAt: NOW,
          credentials: { oauthAccessToken: "openai-secret" },
          config: {},
          provenance: {
            source: "auth-flow",
            updatedAt: NOW,
          },
        },
      },
    }))
    mockPingProvider.mockImplementation(async (provider, _config, options) => {
      const maxAttempts = options?.attemptPolicy?.maxAttempts ?? 3
      await options?.onAttemptStart?.(1, maxAttempts)
      if (provider === "openai-codex") {
        return {
          ok: false,
          classification: "network-error",
          message: "provider ping timed out after 5000ms",
          attempts: [1],
        }
      }
      return { ok: true, message: "ok", attempts: [1] }
    })

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 1, "Providers", "needs attention")
    expect(prompt).toContain("provider ping timed out after 5000ms")
    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.lanes.outward).toMatchObject({
      provider: "openai-codex",
      model: "gpt-5.4",
    })
  })

  it("shows an everything-ready next move when every connect capability is already available", async () => {
    emitTestEvent("provider cli connect menu everything ready")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-everything-ready-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-everything-ready-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const workbenchMcpPath = path.join(homeDir, "Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP")
    fs.mkdirSync(path.dirname(workbenchMcpPath), { recursive: true })
    fs.writeFileSync(workbenchMcpPath, "#!/bin/sh\n", "utf-8")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        teams: { enabled: true },
        bluebubbles: { enabled: true },
        mail: { enabled: true },
        voice: { enabled: true },
        a2a: { enabled: true },
      }
    })
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "openai-codex",
          model: "gpt-5.4",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeProviderCredentialPool(homeDir, credentialPool({
      providers: {
        ...credentialPool().providers,
        "openai-codex": {
          provider: "openai-codex",
          revision: "cred_openai_connect_everything_ready",
          updatedAt: NOW,
          credentials: { oauthAccessToken: "openai-secret" },
          config: {},
          provenance: {
            source: "auth-flow",
            updatedAt: NOW,
          },
        },
      },
    }))
    writeRuntimeConfig("Slugger", {
      integrations: {
        perplexityApiKey: "pplx-secret",
        openaiEmbeddingsApiKey: "embed-secret",
        elevenLabsApiKey: "eleven-secret",
        elevenLabsVoiceId: "voice_123",
      },
      teams: {
        clientId: "teams-client-id",
        clientSecret: "teams-secret",
        tenantId: "tenant-id",
      },
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        registryPath: "/tmp/ouro-mailroom/registry.json",
        storePath: "/tmp/ouro-mailroom",
        privateKeys: {
          mail_slugger_test: "-----BEGIN PRIVATE KEY-----\ntest\n-----END PRIVATE KEY-----",
        },
      },
    })
    writeMachineIdentity(homeDir, "machine_everything_ready")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/machines/machine_everything_ready/config", runtimeConfigSecret({
      bluebubbles: {
        serverUrl: "http://127.0.0.1:1234",
        password: "bb-password",
        accountId: "default",
      },
      voice: {
        whisperCliPath: "/opt/homebrew/bin/whisper-cli",
        whisperModelPath: "/models/ggml-base.en.bin",
      },
    }))
    mockPingProvider.mockImplementation(async (provider) => {
      if (provider === "openai-codex") return { ok: true, message: "ok", attempts: [1] }
      if (provider === "minimax") return { ok: true, message: "ok", attempts: [1] }
      throw new Error(`unexpected provider ${provider}`)
    })

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    expect(joinedPrompt(prompts)).toContain("Everything here is already connected.")
  })

  it("renders transient provider-read trouble as attention in the root connect bay", async () => {
    emitTestEvent("provider cli connect menu transient provider trouble")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-transient-provider-trouble-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-transient-provider-trouble-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeUnavailableProviderCredentialPool("Slugger", "ETIMEDOUT while reading vault")

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    expectConnectStatus(joinedPrompt(prompts), 1, "Providers", "needs attention")
  })

  it("renders locked provider access with an unlock next move in the root connect bay", async () => {
    emitTestEvent("provider cli connect menu provider locked")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-provider-locked-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-provider-locked-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "openai-codex",
          model: "gpt-5.4",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeUnavailableProviderCredentialPool("Slugger", "vault locked on this machine")

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 1, "Providers", "locked")
    expect(prompt).toContain("ouro vault unlock --agent Slugger")
  })

  it("treats generic provider vault read failures as self-recovering, not unlockable, in the root connect bay", async () => {
    emitTestEvent("provider cli connect menu provider unlock repair")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-provider-unlock-repair-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-provider-unlock-repair-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "openai-codex",
          model: "gpt-5.4",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeUnavailableProviderCredentialPool("Slugger", "vault backend refused the request")

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 1, "Providers", "needs attention")
    expect(prompt).not.toContain("ouro vault unlock")
  })

  it("keeps a rejected saved unlock secret loud and unlockable in the root connect bay", async () => {
    emitTestEvent("provider cli connect menu provider rejected unlock repair")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-provider-rejected-unlock-repair-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-provider-rejected-unlock-repair-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "openai-codex",
          model: "gpt-5.4",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeUnavailableProviderCredentialPool("Slugger", "bw CLI rejected the saved vault unlock secret for this machine")

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 1, "Providers", "locked")
    expect(prompt).toContain("ouro vault unlock --agent Slugger")
  })

  it("keeps the connect bay usable when provider verification throws unexpectedly", async () => {
    emitTestEvent("provider cli connect menu provider health throws")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-provider-health-throws-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-provider-health-throws-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())
    mockProviderCredentials.refreshProviderCredentialPool.mockImplementationOnce(async (_agentName, options) => {
      options?.onProgress?.("opening credential vault")
      throw new Error("vault subprocess crashed")
    })

    const prompts: string[] = []
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    })
    const result = await runOuroCli(["connect", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")
    const prompt = joinedPrompt(prompts)

    expect(result).toBe("connect cancelled.")
    expect(output).toContain("Slugger: checking the providers in agent.json")
    expectConnectStatus(prompt, 1, "Providers", "needs attention")
    expect(prompt).toContain("run: ouro auth verify --agent Slugger")
  })

  it("includes a runnable next-step command when the recommended capability needs setup", async () => {
    emitTestEvent("provider cli connect menu next step command")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-next-step-command-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-next-step-command-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    expect(joinedPrompt(prompts)).toContain("run: ouro connect perplexity --agent Slugger")
  })

  it("keeps the connect bay usable when provider verification throws a string", async () => {
    emitTestEvent("provider cli connect menu provider health throws string")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-provider-health-throws-string-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-provider-health-throws-string-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())
    mockProviderCredentials.refreshProviderCredentialPool.mockImplementationOnce(async (_agentName, options) => {
      options?.onProgress?.("opening credential vault")
      throw "vault subprocess string broke"
    })

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    const prompt = joinedPrompt(prompts)
    expect(result).toBe("connect cancelled.")
    expectConnectStatus(prompt, 1, "Providers", "needs attention")
    expect(prompt).toContain("run: ouro auth verify --agent Slugger")
  })

  it("renders the connect bay with ANSI section styling on TTY terminals", async () => {
    emitTestEvent("provider cli connect menu tty styling")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-tty-styling-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-tty-styling-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      isTTY: true,
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expect(prompt).toContain("\x1b[38;2;84;130;100m─ \x1b[0m")
    expect(stripAnsi(prompt)).toContain("Connect Slugger")
  })

  it("renders the TTY connect bay as the shared wizard surface with humane provider lane labels", async () => {
    emitTestEvent("provider cli connect menu shared wizard")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-shared-wizard-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-shared-wizard-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      isTTY: true,
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    const prompt = joinedPrompt(prompts)
    expect(result).toBe("connect cancelled.")
    expect(prompt).toContain("Recommended next step")
    expect(prompt).toContain("Outward lane")
    expect(prompt).toContain("Inner lane")
    expect(prompt).toContain("Choose a number, or type the capability name.")
  })

  it("keeps the shared wizard stable on wide TTY terminals", async () => {
    emitTestEvent("provider cli connect menu wide tty wizard")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-wide-tty-wizard-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-wide-tty-wizard-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const prompts: string[] = []
    const result = await runOuroCli(
      ["connect", "--agent", "Slugger"],
      makeCliDeps(homeDir, bundlesRoot, {
        isTTY: true,
        promptInput: async (question) => {
          prompts.push(question)
          return "cancel"
        },
        ...( { stdoutColumns: 132 } as Record<string, unknown>),
      }),
    )

    const promptLines = joinedPrompt(prompts).split("\n")
    expect(result).toBe("connect cancelled.")
    expect(promptLines.some((line) => line.includes("Recommended next step"))).toBe(true)
    expect(promptLines.some((line) => line.includes("Providers"))).toBe(true)
    expect(promptLines.some((line) => line.includes("Portable"))).toBe(true)
    expect(promptLines.some((line) => line.includes("This machine"))).toBe(true)
  })

  it("treats missing agent.json provider selection as setup work in the root connect bay", async () => {
    emitTestEvent("provider cli connect menu missing agent json provider")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-missing-agent-json-provider-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-missing-agent-json-provider-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      delete config.humanFacing
    })
    writeProviderCredentialPool(homeDir, credentialPool())

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 1, "Providers", "needs setup")
    expect(prompt).toContain("run: ouro use --agent Slugger --lane outward --provider <provider> --model <model>")
  })

  it("shows unknown provider readiness when another lane blocks the live check", async () => {
    emitTestEvent("provider cli connect menu stale readiness")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-stale-readiness-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-stale-readiness-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "openai-codex",
          model: "gpt-5.4",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "github-copilot",
          model: "gpt-4o",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {
        inner: {
          status: "stale",
          provider: "github-copilot",
          model: "gpt-4o",
          checkedAt: NOW,
          credentialRevision: "cred_ghc_stale",
          reason: "previous ping expired",
        },
      },
    }))
    writeProviderCredentialPool(homeDir, credentialPool({
      providers: {
        ...credentialPool().providers,
        "github-copilot": {
          provider: "github-copilot",
          revision: "cred_ghc_stale",
          updatedAt: NOW,
          credentials: {},
          config: { baseUrl: "https://api.copilot.example.com" },
          provenance: {
            source: "manual",
            updatedAt: NOW,
          },
        },
      },
    }))

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expect(prompt).toContain("live check did not complete yet")
    expectConnectStatus(prompt, 1, "Providers", "needs credentials")
  })

  it("renders provider repair status in the connect bay when bindings need auth or attention", async () => {
    emitTestEvent("provider cli connect menu provider statuses")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-provider-statuses-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-provider-statuses-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "openai-codex",
          model: "gpt-5.4",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeProviderCredentialPool(homeDir, credentialPool())
    let prompts: string[] = []
    let result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))
    expect(result).toBe("connect cancelled.")
    let prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 1, "Providers", "needs credentials")
    expect(prompt).toContain("credentials missing")

    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "github-copilot",
          model: "gpt-4o",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: NOW,
        },
      },
      readiness: {
        outward: {
          status: "failed",
          provider: "github-copilot",
          model: "gpt-4o",
          checkedAt: NOW,
          credentialRevision: "cred_ghc_status",
          error: "bad token",
        },
      },
    }))
    writeProviderCredentialPool(homeDir, credentialPool({
      providers: {
        ...credentialPool().providers,
        "github-copilot": {
          provider: "github-copilot",
          revision: "cred_ghc_status",
          updatedAt: NOW,
          credentials: {},
          config: { baseUrl: "https://api.copilot.example.com" },
          provenance: {
            source: "manual",
            updatedAt: NOW,
          },
        },
      },
    }))
    prompts = []
    mockPingProvider.mockImplementation(async (provider) => {
      if (provider === "github-copilot") return { ok: false, message: "bad token", attempts: [1] }
      return { ok: true, message: "ok", attempts: [1] }
    })
    result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))
    expect(result).toBe("connect cancelled.")
    prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 1, "Providers", "needs attention")
    expect(prompt).toContain("failed live check: bad token")

    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "github-copilot",
          model: "gpt-4o",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: NOW,
        },
      },
      readiness: {
        outward: {
          status: "stale",
          provider: "github-copilot",
          model: "gpt-4o",
          checkedAt: NOW,
          credentialRevision: "cred_ghc_status",
        },
      },
    }))
    prompts = []
    mockPingProvider.mockImplementation(async () => ({ ok: true, message: "ok", attempts: [1] }))
    result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))
    expect(result).toBe("connect cancelled.")
    prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 1, "Providers", "ready")
  })

  it("clears cached failed-live-check wording once a fresh live provider check succeeds", async () => {
    emitTestEvent("provider cli connect menu clears stale failed readiness")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-failed-readiness-fallback-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-failed-readiness-fallback-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "openai-codex",
          model: "gpt-5.4",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {
        outward: {
          status: "failed",
          provider: "openai-codex",
          model: "gpt-5.4",
          checkedAt: NOW,
          credentialRevision: "cred_openai_fallback",
        },
      },
    }))
    writeProviderCredentialPool(homeDir, credentialPool({
      providers: {
        ...credentialPool().providers,
        "openai-codex": {
          provider: "openai-codex",
          revision: "cred_openai_fallback",
          updatedAt: NOW,
          credentials: { oauthAccessToken: "openai-secret" },
          config: {},
          provenance: {
            source: "auth-flow",
            updatedAt: NOW,
          },
        },
      },
    }))
    const healthSpy = vi.spyOn(agentConfigCheck, "checkAgentConfigWithProviderHealth").mockResolvedValueOnce({ ok: true })

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))
    healthSpy.mockRestore()

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 1, "Providers", "ready")
    expect(prompt).toContain("Outward lane: openai-codex / gpt-5.4")
    expect(prompt).toContain("ready")
    expect(prompt).not.toContain("failed live check: unknown error")
  })

  it("clears cached stale wording once a fresh live provider check succeeds", async () => {
    emitTestEvent("provider cli connect menu clears stale readiness")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-stale-readiness-fallback-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-stale-readiness-fallback-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "github-copilot",
          model: "gpt-4o",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: NOW,
        },
      },
      readiness: {
        outward: {
          status: "stale",
          provider: "github-copilot",
          model: "gpt-4o",
          checkedAt: NOW,
          credentialRevision: "cred_ghc_stale_fallback",
        },
      },
    }))
    writeProviderCredentialPool(homeDir, credentialPool({
      providers: {
        ...credentialPool().providers,
        "github-copilot": {
          provider: "github-copilot",
          revision: "cred_ghc_stale_fallback",
          updatedAt: NOW,
          credentials: {},
          config: { baseUrl: "https://api.copilot.example.com" },
          provenance: {
            source: "manual",
            updatedAt: NOW,
          },
        },
      },
    }))
    const healthSpy = vi.spyOn(agentConfigCheck, "checkAgentConfigWithProviderHealth").mockResolvedValueOnce({ ok: true })

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))
    healthSpy.mockRestore()

    expect(result).toBe("connect cancelled.")
    expectConnectStatus(joinedPrompt(prompts), 1, "Providers", "ready")
    expect(joinedPrompt(prompts)).not.toContain("live check is stale")
  })

  it("shows providers as ready in the connect bay when both lanes are configured and healthy", async () => {
    emitTestEvent("provider cli connect menu provider ready")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-provider-ready-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-provider-ready-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {
        outward: {
          status: "ready",
          provider: "anthropic",
          model: "claude-opus-4-6",
          checkedAt: NOW,
          credentialRevision: "cred_anthropic_1",
        },
        inner: {
          status: "ready",
          provider: "minimax",
          model: "MiniMax-M2.5",
          checkedAt: NOW,
          credentialRevision: "cred_minimax_1",
        },
      },
    }))
    writeProviderCredentialPool(homeDir, credentialPool())

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    expectConnectStatus(joinedPrompt(prompts), 1, "Providers", "ready")
  })

  it("uses a bounded one-attempt provider check while the root connect bay verifies providers", async () => {
    emitTestEvent("provider cli connect menu bounded live provider check")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-provider-retry-progress-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-provider-retry-progress-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "openai-codex",
          model: "gpt-5.4",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
    }))
    writeProviderCredentialPool(homeDir, credentialPool({
      providers: {
        ...credentialPool().providers,
        "openai-codex": {
          provider: "openai-codex",
          revision: "cred_openai_live_progress",
          updatedAt: NOW,
          credentials: { oauthAccessToken: "openai-secret" },
          config: {},
          provenance: {
            source: "auth-flow",
            updatedAt: NOW,
          },
        },
      },
    }))
    mockPingProvider.mockImplementation(async (provider, _config, options) => {
      if (provider === "minimax") {
        const maxAttempts = options?.attemptPolicy?.maxAttempts ?? 3
        await options?.onAttemptStart?.(1, maxAttempts)
      }
      return { ok: true, attempts: [] }
    })

    const prompts: string[] = []
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    })
    const result = await runOuroCli(["connect", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toBe("connect cancelled.")
    expect(output).toContain("checking minimax / MiniMax-M2.5")
    expect(output).not.toContain("attempt 1 of 3")
    expect(output).not.toContain("retrying now")
    expect(mockPingProvider).toHaveBeenCalledWith("minimax", { apiKey: "minimax-secret" }, expect.objectContaining({
      attemptPolicy: { maxAttempts: 1, baseDelayMs: 0, backoffMultiplier: 2 },
      timeoutMs: 5_000,
    }))
  })

  it("keeps connect menu fallbacks compact for noninteractive shells and alternate choices", async () => {
    emitTestEvent("provider cli connect menu fallbacks")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-fallbacks-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-fallbacks-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeMachineIdentity(homeDir, "machine_menu")

    const noninteractive = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(noninteractive).toContain("Connect Slugger")
    expect(noninteractive).toContain("Recommended next step")
    expect(noninteractive).toContain("ouro connect providers --agent Slugger")
    expect(noninteractive).toContain("ouro connect perplexity --agent Slugger")
    expect(noninteractive).toContain("ouro connect embeddings --agent Slugger")
    expect(noninteractive).toContain("ouro connect teams --agent Slugger")
    expect(noninteractive).toContain("ouro connect bluebubbles --agent Slugger")
    expect(noninteractive).toContain("ouro connect mail --agent Slugger")
    expect(noninteractive).toContain("ouro connect voice --agent Slugger")
    expect(noninteractive).toContain("ouro connect a2a --agent Slugger")
    expect(noninteractive).toContain("ouro connect workbench --agent Slugger")

    const blueBubblesAnswers = ["5", "http://127.0.0.1:1234", "", "", "", "", "clawdbot"]
    const blueBubbles = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async () => blueBubblesAnswers.shift() ?? "",
      promptSecret: async () => "bb-password",
    }))
    expect(blueBubbles).toContain("BlueBubbles attached for Slugger on this machine")
    expect(blueBubbles).toContain("runtime/machines/machine_menu/config")
    expect(blueBubbles).not.toContain("bb-password")

    const providerAuth = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => "unknown",
    }))
    expect(providerAuth).toBe("connect cancelled.")

    const cancelled = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => "cancel",
    }))
    expect(cancelled).toBe("connect cancelled.")
  })

  it("routes providers, embeddings, and Teams from the root connect bay menu", async () => {
    emitTestEvent("provider cli connect menu dispatch")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-dispatch-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-dispatch-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const runAuthFlow = vi.fn(async ({ agentName, provider }: { agentName: string; provider: string }) => {
      writeProviderCredentialPool(homeDir, credentialPool({
        providers: {
          ...credentialPool().providers,
          minimax: {
            provider: "minimax",
            revision: "cred_minimax_dispatch",
            updatedAt: NOW,
            credentials: { apiKey: "minimax-dispatch-key" },
            config: {},
            provenance: { source: "manual", updatedAt: NOW },
          },
        },
      }), agentName)
      return { message: `authenticated ${agentName} with ${provider}` }
    })
    const providers = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      runAuthFlow,
      promptInput: async (question) => question.includes("Provider: ") ? "minimax" : "1",
    }))
    expect(providers).toContain("authenticated Slugger with minimax")

    const embeddings = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async () => "3",
      promptSecret: async () => "embed-secret",
    }))
    expect(embeddings).toContain("Embeddings connected for Slugger")

    const teamAnswers = ["4", "teams-client-id", "teams-tenant-id", ""]
    const teams = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async () => teamAnswers.shift() ?? "",
      promptSecret: async () => "teams-secret",
    }))
    expect(teams).toContain("Teams connected for Slugger")
  })

  it("connects OpenAI embeddings through a hidden guided flow", async () => {
    emitTestEvent("provider cli connect embeddings")
    const bundlesRoot = makeTempDir("provider-cli-connect-embeddings-bundles")
    const homeDir = makeTempDir("provider-cli-connect-embeddings-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptSecret: async (question) => {
        expect(question).toBe("OpenAI embeddings API key: ")
        return "emb-secret"
      },
    })
    const result = await runOuroCli(["connect", "embeddings", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("Embeddings connected for Slugger")
    expect(result).toContain("embeddings")
    expect(result).toContain("running agent: daemon is not running; next `ouro up` will load the change")
    expect(result).not.toContain("emb-secret")
    expect(output).toContain("Connect embeddings for Slugger")
    expect(output).toContain("... saving embeddings")
    expect(output).toContain("... verifying embeddings")
    expect(output).toContain("storing integrations.openaiEmbeddingsApiKey")
    expect(output).toContain("✓ verifying embeddings")
    expect(output).toContain("... applying change to running Slugger")
    expect(output).not.toContain("emb-secret")

    const stored = readRuntimeSecret("Slugger")
    expect(stored.config).toMatchObject({
      integrations: {
        openaiEmbeddingsApiKey: "emb-secret",
      },
    })
  })

  it("does not claim Perplexity is connected when the live check fails", async () => {
    emitTestEvent("provider cli connect perplexity verify failure")
    const bundlesRoot = makeTempDir("provider-cli-connect-perplexity-verify-failure-bundles")
    const homeDir = makeTempDir("provider-cli-connect-perplexity-verify-failure-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    fetchMock.mockResolvedValueOnce(mockJsonResponse({
      error: { message: "bad api key" },
    }, {
      ok: false,
      status: 401,
      statusText: "Unauthorized",
    }))

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptSecret: async () => "pplx-secret",
    })
    const result = await runOuroCli(["connect", "perplexity", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("Perplexity key was saved for Slugger, but the live check failed")
    expect(result).toContain("stored: vault:Slugger:runtime/config")
    expect(result).toContain("live check:")
    expect(result).not.toContain("Perplexity connected for Slugger")
    expect(output).toContain("✗ verifying Perplexity search")
  })

  it("renders a shared TTY failure board when Perplexity live verification fails", async () => {
    emitTestEvent("provider cli connect perplexity tty verify failure")
    const bundlesRoot = makeTempDir("provider-cli-connect-perplexity-tty-verify-failure-bundles")
    const homeDir = makeTempDir("provider-cli-connect-perplexity-tty-verify-failure-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    fetchMock.mockResolvedValueOnce(mockJsonResponse({
      error: { message: "bad api key" },
    }, {
      ok: false,
      status: 401,
      statusText: "Unauthorized",
    }))

    const result = await runOuroCli(["connect", "perplexity", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      isTTY: true,
      stdoutColumns: 88,
      promptSecret: async () => "pplx-secret",
    }))

    expect(result).toContain("Capability needs attention")
    expect(result).toContain("Perplexity search was saved, but the live check failed.")
    expect(result).toContain("What changed")
    expect(result).toContain("Next moves")
  })

  it("does not claim embeddings are connected when the live check fails", async () => {
    emitTestEvent("provider cli connect embeddings verify failure")
    const bundlesRoot = makeTempDir("provider-cli-connect-embeddings-verify-failure-bundles")
    const homeDir = makeTempDir("provider-cli-connect-embeddings-verify-failure-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    fetchMock.mockResolvedValueOnce(mockJsonResponse({
      error: { message: "bad embeddings key" },
    }, {
      ok: false,
      status: 401,
      statusText: "Unauthorized",
    }))

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptSecret: async () => "emb-secret",
    })
    const result = await runOuroCli(["connect", "embeddings", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("Embeddings key was saved for Slugger, but the live check failed")
    expect(result).toContain("stored: vault:Slugger:runtime/config")
    expect(result).toContain("live check:")
    expect(result).not.toContain("Embeddings connected for Slugger")
    expect(output).toContain("✗ verifying embeddings")
  })

  it("verifies saved portable capabilities when the root connect bay opens", async () => {
    emitTestEvent("provider cli connect menu live capability verification")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-live-capability-verification-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-live-capability-verification-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())
    writeRuntimeConfig("Slugger", {
      integrations: {
        perplexityApiKey: "pplx-secret",
        openaiEmbeddingsApiKey: "emb-secret",
      },
    })

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expect(prompt).toContain("verified live just now")
    expectConnectStatus(prompt, 2, "Perplexity search", "ready")
    expectConnectStatus(prompt, 3, "Embeddings", "ready")
  })

  it("marks saved portable capabilities as needing attention when their live checks fail", async () => {
    emitTestEvent("provider cli connect menu failed capability verification")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-failed-capability-verification-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-failed-capability-verification-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())
    writeRuntimeConfig("Slugger", {
      integrations: {
        perplexityApiKey: "pplx-secret",
        openaiEmbeddingsApiKey: "emb-secret",
      },
    })
    fetchMock
      .mockResolvedValueOnce(mockJsonResponse({
        error: { message: "bad perplexity key" },
      }, {
        ok: false,
        status: 401,
        statusText: "Unauthorized",
      }))
      .mockResolvedValueOnce(mockJsonResponse({
        error: { message: "bad embeddings key" },
      }, {
        ok: false,
        status: 401,
        statusText: "Unauthorized",
      }))

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 2, "Perplexity search", "needs attention")
    expectConnectStatus(prompt, 3, "Embeddings", "needs attention")
    expect(prompt).toContain("live check failed: 401 bad perplexity key")
    expect(prompt).toContain("live check failed: 401 bad embeddings key")
  })

  it("connects Teams through a guided flow and enables the sense", async () => {
    emitTestEvent("provider cli connect teams")
    const bundlesRoot = makeTempDir("provider-cli-connect-teams-bundles")
    const homeDir = makeTempDir("provider-cli-connect-teams-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const answers = [
      "teams-client-id",
      "teams-tenant-id",
      "teams-managed-identity",
    ]
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async (question) => {
        expect(question).not.toContain("secret")
        return answers.shift() ?? ""
      },
      promptSecret: async (question) => {
        expect(question).toBe("Teams client secret: ")
        return "teams-secret"
      },
    })
    const result = await runOuroCli(["connect", "teams", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("Teams connected for Slugger")
    expect(result).toContain("senses.teams.enabled = true")
    expect(result).toContain("run `ouro up` so the daemon picks up the Teams sense change")
    expect(result).not.toContain("teams-secret")
    expect(output).toContain("Connect Teams for Slugger")
    expect(output).toContain("... saving Teams setup")
    expect(output).toContain("storing teams.clientId")
    expect(output).toContain("storing teams.clientSecret")
    expect(output).toContain("storing teams.tenantId")
    expect(output).not.toContain("teams-secret")

    const stored = readRuntimeSecret("Slugger")
    expect(stored.config).toMatchObject({
      teams: {
        clientId: "teams-client-id",
        clientSecret: "teams-secret",
        tenantId: "teams-tenant-id",
        managedIdentityClientId: "teams-managed-identity",
      },
    })
    expect(readAgentConfig(bundlesRoot, "Slugger").senses).toMatchObject({
      teams: { enabled: true },
    })
  })

  it("connects Telegram with hidden token entry and canonical private ids", async () => {
    emitTestEvent("provider cli connect telegram")
    const bundlesRoot = makeTempDir("provider-cli-connect-telegram-bundles")
    const homeDir = makeTempDir("provider-cli-connect-telegram-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const answers = ["424242", "424242"]
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async (question) => {
        expect(question).toBe("Telegram bot token: ")
        return "123456:private-bot-token"
      },
    })

    const result = await runOuroCli(["connect", "telegram", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("Telegram connected for Slugger")
    expect(result).not.toContain("private-bot-token")
    expect(output).not.toContain("private-bot-token")
    expect(readRuntimeSecret("Slugger").config).toMatchObject({
      telegramBotToken: "123456:private-bot-token",
      telegramAuthorizedUserId: "424242",
      telegramAuthorizedChatId: "424242",
    })
    expect(readAgentConfig(bundlesRoot, "Slugger").senses).toMatchObject({ telegram: { enabled: true } })
  })

  describe("for an agent that runs on ouro-v2", () => {
    const lane = { provider: "anthropic", model: "claude-opus-4-6" }

    function v2Agent(): { bundlesRoot: string; homeDir: string } {
      const bundlesRoot = makeTempDir("provider-cli-connect-v2-bundles")
      const bundleRoot = agentRoot(bundlesRoot, "Slugger")
      writeJson(path.join(bundleRoot, "agent.json"), {
        version: 2, enabled: true, outward: lane, inner: lane,
        providerFallback: { outward: [{ provider: "minimax", model: "m" }], inner: [] },
        senses: { imessage: { enabled: true } },
      })
      writeJson(path.join(bundleRoot, "state", "daemon.json"), { pid: process.pid })
      return { bundlesRoot, homeDir: makeTempDir("provider-cli-connect-v2-home") }
    }

    it("`ouro use` leaves the test and the change to ouro-v2, and passes its exit code on", async () => {
      const { bundlesRoot, homeDir } = v2Agent()
      // ouro-v2 syncs its own agents, so `ouro` runs no sync here and prints no sync line.
      writeJson(path.join(agentRoot(bundlesRoot, "Slugger"), "agent.json"), { ...readAgentConfig(bundlesRoot, "Slugger"), sync: { enabled: true, remote: "origin" } })
      const runV2Command = vi.fn<NonNullable<OuroCliDeps["runV2Command"]>>(async () => 0)
      const setExitCode = vi.fn()
      const deps = makeCliDeps(homeDir, bundlesRoot, { runV2Command, setExitCode })
      const use = (...extra: string[]) => runOuroCli(["use", "--agent", "Slugger", "--lane", "inner", "--provider", "minimax", "--model", "MiniMax-M2.5", ...extra], deps)
      const args = ["models", "--use", "MiniMax-M2.5", "--lane", "inner", "--provider", "minimax", "--bundle", agentRoot(bundlesRoot, "Slugger")]
      const before = readAgentConfig(bundlesRoot, "Slugger")

      expect(await use()).toBe("")
      expect(runV2Command.mock.calls).toEqual([["models", args]])
      expect(setExitCode).not.toHaveBeenCalled()

      runV2Command.mockResolvedValueOnce(1)
      expect(await use()).toBe("")
      expect(setExitCode).toHaveBeenCalledWith(1)

      runV2Command.mockResolvedValueOnce(null)
      await expect(use()).rejects.toMatchObject({ code: "v2-missing", message: expect.stringContaining(`its model wasn't changed`) })

      runV2Command.mockClear()
      await expect(use("--force")).rejects.toMatchObject({ code: "v1-only-flag", message: expect.stringMatching(/run: ouro use --agent Slugger --lane inner --provider minimax --model MiniMax-M2\.5$/) })
      expect(runV2Command).not.toHaveBeenCalled()
      expect(readAgentConfig(bundlesRoot, "Slugger")).toEqual(before)
    })

    it.each([
      { typed: ["auth", "verify", "--agent", "Slugger"], args: ["--test"] },
      { typed: ["auth", "verify", "--agent", "Slugger", "--provider", "minimax"], args: ["--test", "--provider", "minimax"] },
      { typed: ["check", "--agent", "Slugger", "--lane", "inner"], args: ["--test", "--lane", "inner"] },
    ])("ouro $typed.0 leaves the live test to ouro-v2 with $args, and passes its exit code on", async ({ typed, args }) => {
      const { bundlesRoot, homeDir } = v2Agent()
      const runV2Command = vi.fn<NonNullable<OuroCliDeps["runV2Command"]>>(async () => 3)
      const setExitCode = vi.fn()
      const writeStderr = vi.fn()
      const deps = makeCliDeps(homeDir, bundlesRoot, { runV2Command, setExitCode, writeStderr })

      expect(await runOuroCli(typed, deps)).toBe("")
      expect(writeStderr).toHaveBeenCalledBefore(runV2Command)
      expect(writeStderr).toHaveBeenCalledWith(expect.stringContaining(args[2] ?? "models"))
      expect(runV2Command.mock.calls).toEqual([["models", ["models", ...args, "--bundle", agentRoot(bundlesRoot, "Slugger")]]])
      expect(setExitCode).toHaveBeenCalledWith(3)

      runV2Command.mockResolvedValueOnce(null)
      await expect(runOuroCli(typed, deps)).rejects.toMatchObject({ code: "v2-missing", message: expect.stringContaining("its models weren't tested") })
    })

    it("`ouro auth verify` refuses a provider ouro-v2 doesn't have", async () => {
      const { bundlesRoot, homeDir } = v2Agent()
      const runV2Command = vi.fn(async () => 0)

      await expect(runOuroCli(["auth", "verify", "--agent", "Slugger", "--provider", "azure"], makeCliDeps(homeDir, bundlesRoot, { runV2Command })))
        .rejects.toMatchObject({ code: "provider-not-on-v2" })
      expect(runV2Command).not.toHaveBeenCalled()
    })

    it("`ouro use` refuses a provider ouro-v2 doesn't have", async () => {
      const { bundlesRoot, homeDir } = v2Agent()
      const runV2Command = vi.fn(async () => 0)

      await expect(runOuroCli(["use", "--agent", "Slugger", "--lane", "outward", "--provider", "azure", "--model", "gpt-5"], makeCliDeps(homeDir, bundlesRoot, { runV2Command })))
        .rejects.toMatchObject({ code: "provider-not-on-v2", message: expect.stringContaining("Slugger runs on ouro-v2, which has no azure provider. Pick one of: anthropic,") })
      expect(runV2Command).not.toHaveBeenCalled()
    })

    it("asks which provider `ouro auth` means when the agent's own is one only ouro-v2 has", async () => {
      const { bundlesRoot, homeDir } = v2Agent()
      writeJson(path.join(agentRoot(bundlesRoot, "Slugger"), "agent.json"), { version: 2, outward: { provider: "openai", model: "m" }, inner: lane })
      await expect(runOuroCli(["auth", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))).rejects.toThrow("unsupported provider 'openai'")
    })
  })

  it("rejects persistent Telegram setup for SerpentGuide before prompting", async () => {
    emitTestEvent("provider cli connect telegram serpent guide")
    const bundlesRoot = makeTempDir("provider-cli-connect-telegram-serpent-bundles")
    const homeDir = makeTempDir("provider-cli-connect-telegram-serpent-home")
    const promptInput = vi.fn(async () => "424242")
    const promptSecret = vi.fn(async () => "123456:private-bot-token")

    await expect(runOuroCli(["connect", "telegram", "--agent", "SerpentGuide"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput,
      promptSecret,
    }))).rejects.toThrow("SerpentGuide has no persistent runtime credentials")
    expect(promptInput).not.toHaveBeenCalled()
    expect(promptSecret).not.toHaveBeenCalled()
  })

  it("rejects an invalid Telegram bot token before asking for ids or storing config", async () => {
    emitTestEvent("provider cli connect telegram invalid token")
    const bundlesRoot = makeTempDir("provider-cli-connect-telegram-invalid-token-bundles")
    const homeDir = makeTempDir("provider-cli-connect-telegram-invalid-token-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const promptInput = vi.fn(async () => "424242")

    await expect(runOuroCli(["connect", "telegram", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput,
      promptSecret: async () => "not a bot token",
    }))).rejects.toThrow("Telegram bot token has an invalid format")
    expect(promptInput).not.toHaveBeenCalled()
    expect(mockVaultDeps.rawSecrets.has("Slugger:runtime/config")).toBe(false)
  })

  it("preserves existing runtime config while adding Telegram coordinates", async () => {
    emitTestEvent("provider cli connect telegram preserves runtime config")
    const bundlesRoot = makeTempDir("provider-cli-connect-telegram-preserve-bundles")
    const homeDir = makeTempDir("provider-cli-connect-telegram-preserve-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeRuntimeConfig("Slugger", { existingCapability: { enabled: true } })
    resetRuntimeCredentialConfigCache()
    const answers = ["424242", "424242"]

    await runOuroCli(["connect", "telegram", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "123456:private-bot-token",
    }))

    expect(readRuntimeSecret("Slugger").config).toEqual({
      existingCapability: { enabled: true },
      telegramBotToken: "123456:private-bot-token",
      telegramAuthorizedUserId: "424242",
      telegramAuthorizedChatId: "424242",
    })
  })

  it("refuses to overwrite unreadable runtime config during Telegram setup", async () => {
    emitTestEvent("provider cli connect telegram unreadable runtime config")
    const bundlesRoot = makeTempDir("provider-cli-connect-telegram-unreadable-bundles")
    const homeDir = makeTempDir("provider-cli-connect-telegram-unreadable-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/config", "{")
    resetRuntimeCredentialConfigCache()
    const answers = ["424242", "424242"]

    await expect(runOuroCli(["connect", "telegram", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "123456:private-bot-token",
    }))).rejects.toThrow("cannot read existing runtime credentials from vault:Slugger:runtime/config")
    expect(mockVaultDeps.rawSecrets.get("Slugger:runtime/config")).toBe("{")
  })

  it("reports bundle sync when Telegram setup mutates a sync-enabled bundle", async () => {
    emitTestEvent("provider cli connect telegram bundle sync")
    const bundlesRoot = makeTempDir("provider-cli-connect-telegram-sync-bundles")
    const homeDir = makeTempDir("provider-cli-connect-telegram-sync-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.sync = { enabled: true }
    })
    initBundleGit(agentRoot(bundlesRoot, "Slugger"))
    const answers = ["424242", "424242"]

    const result = await runOuroCli(["connect", "telegram", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "123456:private-bot-token",
    }))

    expect(result).toContain("bundle sync: ran post-change sync (remote: origin)")
  })

  it("rejects non-canonical Telegram ids before storing runtime config", async () => {
    emitTestEvent("provider cli connect telegram invalid ids")
    const bundlesRoot = makeTempDir("provider-cli-connect-telegram-invalid-bundles")
    const homeDir = makeTempDir("provider-cli-connect-telegram-invalid-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const answers = ["0042", "42"]

    await expect(runOuroCli(["connect", "telegram", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "123456:private-bot-token",
    }))).rejects.toThrow("canonical positive decimal")
    expect(mockVaultDeps.rawSecrets.has("Slugger:runtime/config")).toBe(false)
  })

  it("renders a richer TTY onboarding board and shared completion board for Teams", async () => {
    emitTestEvent("provider cli connect teams tty boards")
    const bundlesRoot = makeTempDir("provider-cli-connect-teams-tty-bundles")
    const homeDir = makeTempDir("provider-cli-connect-teams-tty-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const answers = [
      "teams-client-id",
      "teams-tenant-id",
      "",
    ]
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      isTTY: true,
      stdoutColumns: 88,
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "teams-secret",
    })
    const result = await runOuroCli(["connect", "teams", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(output).toContain("Connect Teams")
    expect(output).toContain("Unlocks")
    expect(output).toContain("What you need")
    expect(output).toContain("Where it lives")
    expect(result).toContain("Capability connected")
    expect(result).toContain("Teams is ready for Slugger.")
    expect(result).toContain("What changed")
    expect(result).toContain("Next moves")
  })

  it("reports bundle sync from Teams onboarding when the bundle is sync-enabled", async () => {
    emitTestEvent("provider cli connect teams bundle sync")
    const bundlesRoot = makeTempDir("provider-cli-connect-teams-sync-bundles")
    const homeDir = makeTempDir("provider-cli-connect-teams-sync-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.sync = { enabled: true }
    })
    initBundleGit(agentRoot(bundlesRoot, "Slugger"))

    const answers = [
      "teams-client-id",
      "teams-tenant-id",
      "",
    ]
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      promptInput: async () => answers.shift() ?? "",
      promptSecret: async () => "teams-secret",
    })
    const result = await runOuroCli(["connect", "teams", "--agent", "Slugger"], deps)

    expect(result).toContain("bundle sync: ran post-change sync (remote: origin)")
    expect(execFileSync("git", ["log", "--oneline", "-1"], {
      cwd: agentRoot(bundlesRoot, "Slugger"),
      stdio: "pipe",
    }).toString()).toContain("sync: update")
  })

  it("rejects blank required Teams fields before storing anything", async () => {
    emitTestEvent("provider cli connect teams blank fields")
    const bundlesRoot = makeTempDir("provider-cli-connect-teams-blank-bundles")
    const homeDir = makeTempDir("provider-cli-connect-teams-blank-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli(["connect", "teams", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => "",
      promptSecret: async () => "teams-secret",
    }))).rejects.toThrow("Teams client ID cannot be blank")

    await expect(runOuroCli(["connect", "teams", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => "teams-client-id",
      promptSecret: async () => "",
    }))).rejects.toThrow("Teams client secret cannot be blank")

    const tenantAnswers = ["teams-client-id", ""]
    await expect(runOuroCli(["connect", "teams", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => tenantAnswers.shift() ?? "",
      promptSecret: async () => "teams-secret",
    }))).rejects.toThrow("Teams tenant ID cannot be blank")
  })

  it("routes provider auth through the connect hub without making the human remember the auth command", async () => {
    emitTestEvent("provider cli connect providers")
    const bundlesRoot = makeTempDir("provider-cli-connect-providers-bundles")
    const homeDir = makeTempDir("provider-cli-connect-providers-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    mockPingProvider.mockResolvedValue({ ok: true, message: "ok", attempts: 1 })

    const runAuthFlow = vi.fn(async ({ agentName, provider }: { agentName: string; provider: string }) => {
      writeProviderCredentialPool(homeDir, credentialPool({
        providers: {
          minimax: {
            provider: "minimax",
            revision: "cred_minimax_connect",
            updatedAt: NOW,
            credentials: { apiKey: "minimax-key" },
            config: {},
            provenance: { source: "manual", updatedAt: NOW },
          },
        },
      }), agentName)
      return { message: `authenticated ${agentName} with ${provider}` }
    })

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "providers", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      runAuthFlow,
      promptInput: async (question) => {
        prompts.push(question)
        return "minimax"
      },
    }))

    expect(prompts.join("\n")).toContain("Which provider should Slugger use credentials for?")
    expect(result).toContain("authenticated Slugger with minimax")
    expect(runAuthFlow).toHaveBeenCalledWith(expect.objectContaining({
      agentName: "Slugger",
      provider: "minimax",
    }))
  })

  it("shows a direct noninteractive provider-auth fallback for connect providers", async () => {
    emitTestEvent("provider cli connect providers noninteractive")
    const bundlesRoot = makeTempDir("provider-cli-connect-providers-noninteractive-bundles")
    const homeDir = makeTempDir("provider-cli-connect-providers-noninteractive-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const result = await runOuroCli(["connect", "providers", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("Provider auth for Slugger")
    expect(result).toContain("ouro auth --agent Slugger --provider openai-codex")
    expect(result).toContain("ouro auth --agent Slugger --provider anthropic")
    expect(result).toContain("ouro auth --agent Slugger --provider minimax")
    expect(result).toContain("ouro auth --agent Slugger --provider azure")
    expect(result).toContain("ouro auth --agent Slugger --provider github-copilot")
  })

  it("keeps provider auth guardrails friendly when connect providers hits an unknown choice", async () => {
    emitTestEvent("provider cli connect providers invalid choice")
    const bundlesRoot = makeTempDir("provider-cli-connect-providers-invalid-bundles")
    const homeDir = makeTempDir("provider-cli-connect-providers-invalid-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli(["connect", "providers", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async () => "definitely-not-a-provider",
    }))).rejects.toThrow(/Unknown provider 'definitely-not-a-provider'\. Use .*openai-codex.*anthropic.*minimax.*azure.*github-copilot\./)
  })

  it("vault config guards unsupported agents, invalid keys, and unreadable runtime config", async () => {
    emitTestEvent("provider cli vault config guards")
    const bundlesRoot = makeTempDir("provider-cli-vault-config-guards-bundles")
    const homeDir = makeTempDir("provider-cli-vault-config-guards-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    await expect(runOuroCli(
      ["vault", "config", "set", "--agent", "SerpentGuide", "--key", "bluebubbles.password", "--value", "x"],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toThrow("SerpentGuide does not have persistent runtime credentials")
    const serpentStatus = await runOuroCli(
      ["vault", "config", "status", "--agent", "SerpentGuide"],
      makeCliDeps(homeDir, bundlesRoot),
    )
    expect(serpentStatus).toContain("SerpentGuide has no persistent runtime credentials")
    await expect(runOuroCli(
      ["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles", "--value", "x"],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toThrow("runtime config key must be a dotted path")
    await expect(runOuroCli(
      ["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles.password"],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toThrow("secret entry requires an interactive terminal")
    await expect(runOuroCli(
      ["vault", "config", "set", "--agent", "Slugger", "--key", "teams.clientId"],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toThrow("vault config set requires --value")
    const emptyValueFile = path.join(homeDir, "empty-value")
    fs.writeFileSync(emptyValueFile, "\n")
    await expect(runOuroCli(
      ["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles.password", "--value-file", emptyValueFile],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toThrow(`--value-file ${emptyValueFile} is empty.`)
    await expect(runOuroCli(
      ["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles.password", "--value-file", path.join(homeDir, "missing")],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toThrow("could not read --value-file")
    await expect(runOuroCli(
      ["vault", "config", "set", "--agent", "Slugger", "--key", "__proto__.polluted", "--value", "x"],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toThrow("invalid runtime config key segment")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/config", JSON.stringify({ bad: true }))
    resetRuntimeCredentialConfigCache()
    await expect(runOuroCli(
      ["vault", "config", "set", "--agent", "Slugger", "--key", "bluebubbles.password", "--value", "x"],
      makeCliDeps(homeDir, bundlesRoot),
    )).rejects.toThrow("cannot read existing runtime credentials")

    mockVaultDeps.rawSecrets.clear()
    const missing = await runOuroCli(["vault", "config", "status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))
    expect(missing).toContain("status: missing")
    expect(missing).toContain("ouro vault config set --agent Slugger")
  })

  it("provider refresh reloads vault credentials and restarts running agents when possible", async () => {
    emitTestEvent("provider cli refresh")
    const bundlesRoot = makeTempDir("provider-cli-refresh-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const sentCommands: unknown[] = []
    const restartDeps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        sentCommands.push(command)
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") return { ok: true, data: daemonStatusData("Slugger", "running") }
        return { ok: true }
      },
    })
    const restarted = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], restartDeps)
    const restartOutput = ((restartDeps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(restarted).toContain("refreshed in-memory provider credentials for Slugger")
    expect(restarted).toContain("providers: minimax, anthropic")
    expect(restarted).toContain("running agent: restarted Slugger and the daemon reports it running")
    expect(restartOutput).toContain("... refreshing provider credentials")
    expect(restartOutput).toContain("reading vault items for Slugger")
    expect(restartOutput).toContain("✓ refreshing provider credentials")
    expect(restartOutput).toContain("... applying change to running Slugger")
    expect(restartOutput).toContain("checking whether Ouro is already running")
    expect(restartOutput).toContain("asking Ouro to reload Slugger")
    expect(restartOutput).toContain("waiting for Slugger to come back")
    expect(restartOutput).toContain("- reload request accepted")
    expect(restartOutput).toContain("- daemon reports Slugger/private-runtime running")
    expect(restartOutput).toContain("✓ applying change to running Slugger")
    expect(sentCommands).toContainEqual({ kind: "agent.restart", agent: "Slugger", skipConfigCheck: true })

    writeProviderCredentialPool(homeDir, credentialPool({ providers: {} }))
    const none = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      checkSocketAlive: async () => false,
    }))
    expect(none).toContain("providers: none")

    writeUnavailableProviderCredentialPool("Slugger", "vault locked")
    const failed = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      checkSocketAlive: async () => false,
    }))
    expect(failed).toContain("provider credential refresh failed for Slugger: vault locked")
    expect(failed).toContain("ouro vault unlock --agent Slugger")
    expect(failed).toContain("ouro vault replace --agent Slugger")
    expect(failed).not.toContain("daemon is not running")
    expect(failed).not.toContain("restarted Slugger")

    writeProviderCredentialPool(homeDir, credentialPool())
    const skipped = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      checkSocketAlive: async () => true,
      sendCommand: async () => ({ ok: false, error: "restart failed" }),
    }))
    expect(skipped).toContain("daemon restart skipped: restart failed")

    const skippedMessage = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      checkSocketAlive: async () => true,
      sendCommand: async () => ({ ok: false, message: "restart declined" }),
    }))
    expect(skippedMessage).toContain("daemon restart skipped: restart declined")

    const skippedUnknown = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      checkSocketAlive: async () => true,
      sendCommand: async () => ({ ok: false }),
    }))
    expect(skippedUnknown).toContain("daemon restart skipped: unknown daemon error")

    const threw = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      checkSocketAlive: async () => {
        throw new Error("socket broke")
      },
    }))
    expect(threw).toContain("daemon restart skipped: socket broke")

    const threwString = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      checkSocketAlive: async () => {
        throw "socket string broke"
      },
    }))
    expect(threwString).toContain("daemon restart skipped: socket string broke")

    const serpent = await runOuroCli(["provider", "refresh", "--agent", "SerpentGuide"], makeCliDeps(homeDir, bundlesRoot))
    expect(serpent).toContain("SerpentGuide has no persistent provider credentials")
  })

  it("provider refresh does not wait for a parked non-autostart worker to become running", async () => {
    emitTestEvent("provider cli refresh parked non-autostart worker")
    const bundlesRoot = makeTempDir("provider-cli-refresh-parked-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-parked-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const sentCommands: unknown[] = []
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => Date.parse(NOW),
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        sentCommands.push(command)
        if (command.kind === "agent.restart") {
          return { ok: true, message: "restart skipped for parked non-autostart agent 'Slugger'" }
        }
        if (command.kind === "daemon.status") {
          throw new Error("provider refresh should not poll status after a parked restart skip")
        }
        return { ok: true }
      },
    })

    const result = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("running agent: restart skipped for parked non-autostart agent 'Slugger'")
    expect(output).toContain("asking Ouro to reload Slugger")
    expect(output).not.toContain("waiting for Slugger to come back")
    expect(sentCommands).toEqual([{ kind: "agent.restart", agent: "Slugger", skipConfigCheck: true }])
  })

  it("provider refresh times out cleanly when the daemon never reports the agent running again", async () => {
    emitTestEvent("provider cli refresh runtime-apply-timeout")
    const bundlesRoot = makeTempDir("provider-cli-refresh-timeout-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-timeout-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    let nowMs = 0
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => nowMs,
      sleep: async (ms) => { nowMs += ms },
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") return { ok: true, data: daemonStatusData("Slugger", "starting") }
        return { ok: true }
      },
    })

    const result = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("running agent: restart requested, but Slugger did not report running before timeout")
    expect(output).toContain("... applying change to running Slugger")
    expect(output).toContain("waiting for Slugger to come back")
    expect(output).toContain("- current worker state: starting")
    expect(output).toContain("✓ applying change to running Slugger")
  })

  it("provider refresh reports a timed out restart request when the daemon never answers", async () => {
    emitTestEvent("provider cli refresh restart-request-timeout")
    const bundlesRoot = makeTempDir("provider-cli-refresh-restart-timeout-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-restart-timeout-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    vi.useFakeTimers()
    vi.setSystemTime(new Date(NOW))
    try {
      const deps = makeCliDeps(homeDir, bundlesRoot, {
        checkSocketAlive: async () => true,
        sendCommand: async (_socketPath, command) => {
          if (command.kind === "agent.restart") return new Promise<never>(() => {})
          return { ok: true }
        },
      })

      const runPromise = runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)
      await vi.advanceTimersByTimeAsync(8_001)
      const result = await runPromise
      const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

      expect(result).toContain("daemon restart skipped: daemon restart request timed out")
      expect(output).toContain("... applying change to running Slugger")
      expect(output).toContain("asking Ouro to reload Slugger")
      expect(output).toContain("✓ applying change to running Slugger")
    } finally {
      vi.useRealTimers()
    }
  })

  it("provider refresh reports a crashed worker during runtime apply", async () => {
    emitTestEvent("provider cli refresh runtime-apply-crashed")
    const bundlesRoot = makeTempDir("provider-cli-refresh-crashed-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-crashed-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") {
          return { ok: true, data: daemonStatusData("Slugger", "crashed", { fixHint: "check logs" }) }
        }
        return { ok: true }
      },
    })

    const result = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("running agent: restart requested, but Slugger/private-runtime crashed before reporting running: check logs")
    expect(output).toContain("... applying change to running Slugger")
  })

  it("provider refresh surfaces an explicit worker error reason during runtime apply", async () => {
    emitTestEvent("provider cli refresh runtime-apply-crashed-error-reason")
    const bundlesRoot = makeTempDir("provider-cli-refresh-crashed-error-reason-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-crashed-error-reason-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") {
          return { ok: true, data: daemonStatusData("Slugger", "crashed", { errorReason: "bad config" }) }
        }
        return { ok: true }
      },
    })

    const result = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)

    expect(result).toContain("running agent: restart requested, but Slugger/private-runtime crashed before reporting running: bad config")
  })

  it("provider refresh still summarizes a crashed worker when no extra reason is available", async () => {
    emitTestEvent("provider cli refresh runtime-apply-crashed-no-reason")
    const bundlesRoot = makeTempDir("provider-cli-refresh-crashed-no-reason-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-crashed-no-reason-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") {
          return { ok: true, data: daemonStatusData("Slugger", "crashed") }
        }
        return { ok: true }
      },
    })

    const result = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)

    expect(result).toContain("running agent: restart requested, but Slugger/private-runtime crashed before reporting running")
    expect(result).not.toContain(": undefined")
  })

  it("provider refresh keeps progress visible when daemon status returns an error response", async () => {
    emitTestEvent("provider cli refresh runtime-apply-status-error")
    const bundlesRoot = makeTempDir("provider-cli-refresh-status-error-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-status-error-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    let nowMs = 0
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => nowMs,
      sleep: async (ms) => { nowMs += ms },
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") return { ok: false, error: "status unavailable" }
        return { ok: true }
      },
    })

    const result = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("running agent: restart requested, but Slugger did not report running before timeout")
    expect(output).toContain("- latest status check: status unavailable")
  })

  it("provider refresh keeps progress visible when daemon status returns only a message", async () => {
    emitTestEvent("provider cli refresh runtime-apply-status-message")
    const bundlesRoot = makeTempDir("provider-cli-refresh-status-message-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-status-message-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    let nowMs = 0
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => nowMs,
      sleep: async (ms) => { nowMs += ms },
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") return { ok: false, message: "status said nope" }
        return { ok: true }
      },
    })

    const result = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("running agent: restart requested, but Slugger did not report running before timeout")
    expect(output).toContain("- latest status check: status said nope")
  })

  it("provider refresh falls back to unknown error text when daemon status returns no detail", async () => {
    emitTestEvent("provider cli refresh runtime-apply-status-unknown")
    const bundlesRoot = makeTempDir("provider-cli-refresh-status-unknown-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-status-unknown-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    let nowMs = 0
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => nowMs,
      sleep: async (ms) => { nowMs += ms },
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") return { ok: false }
        return { ok: true }
      },
    })

    const result = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("running agent: restart requested, but Slugger did not report running before timeout")
    expect(output).toContain("- latest status check: unknown error")
  })

  it("provider refresh keeps progress visible when daemon status throws", async () => {
    emitTestEvent("provider cli refresh runtime-apply-status-throws")
    const bundlesRoot = makeTempDir("provider-cli-refresh-status-throws-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-status-throws-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    let nowMs = 0
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => nowMs,
      sleep: async (ms) => { nowMs += ms },
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") throw "status probe blew up"
        return { ok: true }
      },
    })

    const result = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("running agent: restart requested, but Slugger did not report running before timeout")
    expect(output).toContain("- latest status check: status probe blew up")
  })

  it("provider refresh keeps progress visible when daemon status throws an Error object", async () => {
    emitTestEvent("provider cli refresh runtime-apply-status-error-object")
    const bundlesRoot = makeTempDir("provider-cli-refresh-status-error-object-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-status-error-object-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    let nowMs = 0
    const deps = makeCliDeps(homeDir, bundlesRoot, {
      now: () => nowMs,
      sleep: async (ms) => { nowMs += ms },
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") throw new Error("status error object")
        return { ok: true }
      },
    })

    const result = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("running agent: restart requested, but Slugger did not report running before timeout")
    expect(output).toContain("- latest status check: status error object")
  })

  it("provider refresh explains when daemon status payload is not structured", async () => {
    emitTestEvent("provider cli refresh runtime-apply-unstructured-status")
    const bundlesRoot = makeTempDir("provider-cli-refresh-unstructured-status-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-unstructured-status-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const deps = makeCliDeps(homeDir, bundlesRoot, {
      checkSocketAlive: async () => true,
      sendCommand: async (_socketPath, command) => {
        if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
        if (command.kind === "daemon.status") return { ok: true, data: { definitely: "not-status-payload" } }
        return { ok: true }
      },
    })

    const result = await runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)
    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

    expect(result).toContain("running agent: restart requested; daemon status is unavailable, so verify with `ouro status` if needed")
    expect(output).toContain("daemon status did not include structured worker state")
  })

  it("renders connect bay statuses when the machine-local runtime config is locked or malformed", async () => {
    emitTestEvent("provider cli connect menu machine runtime statuses")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-machine-runtime-statuses-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-machine-runtime-statuses-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())
    writeMachineIdentity(homeDir, "machine_menu_status")
    writeRuntimeConfig("Slugger", {
      integrations: { perplexityApiKey: "pplx-secret", openaiEmbeddingsApiKey: "embed-secret" },
      teams: { clientId: "teams-client-id" },
    })

    const originalGet = mockVaultDeps.rawSecrets.get.bind(mockVaultDeps.rawSecrets)
    mockVaultDeps.rawSecrets.get = ((key: string) => {
      if (key === "Slugger:runtime/machines/machine_menu_status/config") {
        throw new Error("vault locked on this machine")
      }
      return originalGet(key)
    }) as typeof mockVaultDeps.rawSecrets.get
    try {
      const prompts: string[] = []
      const deps = makeCliDeps(homeDir, bundlesRoot, {
        promptInput: async (question) => {
          prompts.push(question)
          return "cancel"
        },
      })
      const locked = await runOuroCli(["connect", "--agent", "Slugger"], deps)
      const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")
      expect(locked).toBe("connect cancelled.")
      expect(output).toContain("... checking current connections")
      expect(output).toContain("loading this machine's settings")
      expectConnectStatus(joinedPrompt(prompts), 5, "BlueBubbles iMessage", "locked")
    } finally {
      mockVaultDeps.rawSecrets.get = originalGet as typeof mockVaultDeps.rawSecrets.get
    }

    mockVaultDeps.rawSecrets.set(
      "Slugger:runtime/machines/machine_menu_status/config",
      "{not-json",
    )
    const prompts: string[] = []
    const malformed = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))
    expect(malformed).toBe("connect cancelled.")
    expectConnectStatus(joinedPrompt(prompts), 5, "BlueBubbles iMessage", "needs attention")
  })

  it("shows BlueBubbles as attached in the connect bay when this machine is already configured", async () => {
    emitTestEvent("provider cli connect menu bluebubbles attached")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-bluebubbles-attached-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-bluebubbles-attached-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        bluebubbles: { enabled: true },
      }
    })
    writeProviderCredentialPool(homeDir, credentialPool())
    writeMachineIdentity(homeDir, "machine_attached")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/machines/machine_attached/config", runtimeConfigSecret({
      bluebubbles: {
        serverUrl: "http://127.0.0.1:1234",
        password: "bb-password",
        accountId: "default",
      },
    }))

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    expectConnectStatus(joinedPrompt(prompts), 5, "BlueBubbles iMessage", "attached")
  })

  it("shows BlueBubbles as not attached when this machine config is incomplete", async () => {
    emitTestEvent("provider cli connect menu bluebubbles incomplete")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-bluebubbles-incomplete-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-bluebubbles-incomplete-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        bluebubbles: { enabled: true },
      }
    })
    writeProviderCredentialPool(homeDir, credentialPool())
    writeMachineIdentity(homeDir, "machine_incomplete")
    mockVaultDeps.rawSecrets.set("Slugger:runtime/machines/machine_incomplete/config", runtimeConfigSecret({
      bluebubbles: {
        password: "bb-password",
        accountId: "default",
      },
    }))

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    expectConnectStatus(joinedPrompt(prompts), 5, "BlueBubbles iMessage", "not attached")
  })

  it("renders portable runtime config trouble clearly in the connect bay", async () => {
    emitTestEvent("provider cli connect menu runtime-config-attention")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-runtime-config-attention-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-runtime-config-attention-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())
    mockVaultDeps.rawSecrets.set("Slugger:runtime/config", "{not-json")

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 2, "Perplexity search", "needs attention")
    expectConnectStatus(prompt, 3, "Embeddings", "needs attention")
    expectConnectStatus(prompt, 4, "Teams", "needs attention")
  })

  it("renders portable runtime config as locked when this machine cannot read the runtime vault item", async () => {
    emitTestEvent("provider cli connect menu runtime-config-locked")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-runtime-config-locked-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-runtime-config-locked-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const originalGet = mockVaultDeps.rawSecrets.get.bind(mockVaultDeps.rawSecrets)
    mockVaultDeps.rawSecrets.get = ((key: string) => {
      if (key === "Slugger:runtime/config") {
        throw new Error("vault locked for runtime config")
      }
      return originalGet(key)
    }) as typeof mockVaultDeps.rawSecrets.get
    try {
      const prompts: string[] = []
      const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
        promptInput: async (question) => {
          prompts.push(question)
          return "cancel"
        },
      }))

      expect(result).toBe("connect cancelled.")
      const prompt = joinedPrompt(prompts)
      expectConnectStatus(prompt, 2, "Perplexity search", "locked")
      expectConnectStatus(prompt, 3, "Embeddings", "locked")
      expectConnectStatus(prompt, 4, "Teams", "locked")
    } finally {
      mockVaultDeps.rawSecrets.get = originalGet as typeof mockVaultDeps.rawSecrets.get
    }
  })

  it("shows missing portable runtime modules when runtime config exists but is incomplete", async () => {
    emitTestEvent("provider cli connect menu runtime-config-incomplete")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-runtime-config-incomplete-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-runtime-config-incomplete-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())
    writeRuntimeConfig("Slugger", {
      integrations: { perplexityApiKey: "pplx-secret" },
      teams: { clientSecret: "teams-secret", tenantId: "tenant-id" },
    })

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    const prompt = joinedPrompt(prompts)
    expectConnectStatus(prompt, 2, "Perplexity search", "ready")
    expectConnectStatus(prompt, 3, "Embeddings", "missing")
    expectConnectStatus(prompt, 4, "Teams", "missing")
  })

  it("keeps Teams marked missing until the sense is enabled, even when credentials already exist", async () => {
    emitTestEvent("provider cli connect menu teams disabled")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-teams-disabled-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-teams-disabled-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())
    writeRuntimeConfig("Slugger", {
      teams: {
        clientId: "teams-client-id",
        clientSecret: "teams-secret",
        tenantId: "tenant-id",
      },
    })

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    expectConnectStatus(joinedPrompt(prompts), 4, "Teams", "missing")
  })

  it("shows Teams as ready in the connect bay when credentials exist and the sense is enabled", async () => {
    emitTestEvent("provider cli connect menu teams ready")
    const bundlesRoot = makeTempDir("provider-cli-connect-menu-teams-ready-bundles")
    const homeDir = makeTempDir("provider-cli-connect-menu-teams-ready-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    updateAgentConfig(bundlesRoot, "Slugger", (config) => {
      config.senses = {
        ...(config.senses ?? {}),
        teams: { enabled: true },
      }
    })
    writeProviderCredentialPool(homeDir, credentialPool())
    writeRuntimeConfig("Slugger", {
      teams: {
        clientId: "teams-client-id",
        clientSecret: "teams-secret",
        tenantId: "tenant-id",
      },
    })

    const prompts: string[] = []
    const result = await runOuroCli(["connect", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot, {
      promptInput: async (question) => {
        prompts.push(question)
        return "cancel"
      },
    }))

    expect(result).toBe("connect cancelled.")
    expectConnectStatus(joinedPrompt(prompts), 4, "Teams", "ready")
  })

  it("provider refresh leaves visible progress when vault refresh throws", async () => {
    emitTestEvent("provider cli refresh throws")
    const bundlesRoot = makeTempDir("provider-cli-refresh-throws-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-throws-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    mockProviderCredentials.refreshProviderCredentialPool.mockImplementationOnce(async (_agentName, options) => {
      options?.onProgress?.("opening credential vault")
      throw new Error("vault subprocess crashed")
    })
    const deps = makeCliDeps(homeDir, bundlesRoot)

    await expect(runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)).rejects.toThrow("vault subprocess crashed")

    const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")
    expect(output).toContain("... refreshing provider credentials")
    expect(output).toContain("opening credential vault")
    expect(output).not.toContain("✓ refreshing provider credentials")
  })

  it("provider refresh resolves the only discovered agent when --agent is omitted", async () => {
    emitTestEvent("provider cli refresh single discovered")
    const bundlesRoot = makeTempDir("provider-cli-refresh-single-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-single-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    const result = await runOuroCli(["provider", "refresh"], makeCliDeps(homeDir, bundlesRoot, {
      listDiscoveredAgents: () => ["Slugger"],
      checkSocketAlive: async () => false,
    }))

    expect(result).toContain("refreshed in-memory provider credentials for Slugger")
  })

  it("provider refresh throws multi-agent guidance when --agent is omitted without prompt support", async () => {
    emitTestEvent("provider cli refresh missing agent throws")
    const bundlesRoot = makeTempDir("provider-cli-refresh-missing-agent-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-missing-agent-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentConfig(bundlesRoot, "Ouroboros")

    await expect(runOuroCli(["provider", "refresh"], makeCliDeps(homeDir, bundlesRoot, {
      listDiscoveredAgents: () => ["Slugger", "Ouroboros"],
    }))).rejects.toThrow("multiple agents found: Slugger, Ouroboros")
    // The error carries the code the command's Ouro AX card names.
    await expect(runOuroCli(["provider", "refresh"], makeCliDeps(homeDir, bundlesRoot, {
      listDiscoveredAgents: () => ["Slugger", "Ouroboros"],
    }))).rejects.toMatchObject({ code: "which-agent" })
  })

  it("connect prompts for an agent when --agent is omitted and multiple bundles exist", async () => {
    emitTestEvent("provider cli connect prompt for agent")
    const bundlesRoot = makeTempDir("provider-cli-connect-agent-prompt-bundles")
    const homeDir = makeTempDir("provider-cli-connect-agent-prompt-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentConfig(bundlesRoot, "Ouroboros")

    const promptInput = vi.fn()
      .mockResolvedValueOnce("2")
      .mockResolvedValueOnce("cancel")

    const result = await runOuroCli(["connect"], makeCliDeps(homeDir, bundlesRoot, {
      listDiscoveredAgents: () => ["Slugger", "Ouroboros"],
      promptInput,
    }))

    expect(promptInput).toHaveBeenNthCalledWith(1, expect.stringContaining("Which agent should this use?"))
    expect(result).toBe("connect cancelled.")
  })

  it("provider refresh uses the default timer path and keeps progress visible when the daemon omits the agent", async () => {
    emitTestEvent("provider cli refresh runtime-apply-missing-worker")
    const bundlesRoot = makeTempDir("provider-cli-refresh-missing-worker-bundles")
    const homeDir = makeTempDir("provider-cli-refresh-missing-worker-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())

    vi.useFakeTimers()
    vi.setSystemTime(new Date(NOW))
    try {
      const deps = makeCliDeps(homeDir, bundlesRoot, {
        checkSocketAlive: async () => true,
        sendCommand: async (_socketPath, command) => {
          if (command.kind === "agent.restart") return { ok: true, summary: "restarted" }
          if (command.kind === "daemon.status") return { ok: true, data: daemonStatusData("OtherAgent", "running") }
          return { ok: true }
        },
      })

      const runPromise = runOuroCli(["provider", "refresh", "--agent", "Slugger"], deps)
      await vi.advanceTimersByTimeAsync(16_000)
      const result = await runPromise
      const output = ((deps as OuroCliDeps & { _output: string[] })._output).join("")

      expect(result).toContain("running agent: restart requested, but Slugger did not report running before timeout")
      expect(output).toContain("- Slugger is not listed by daemon yet")
    } finally {
      vi.useRealTimers()
    }
  })

  it("ouro status --agent renders agent.json provider selection without raw secrets", async () => {
    emitTestEvent("provider cli status cached state")
    const bundlesRoot = makeTempDir("provider-cli-status-bundles")
    const homeDir = makeTempDir("provider-cli-status-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {
        inner: {
          status: "ready",
          provider: "minimax",
          model: "MiniMax-M2.5",
          checkedAt: NOW,
          credentialRevision: "cred_minimax_1",
          attempts: 1,
        },
      },
    }))
    writeProviderCredentialPool(homeDir, credentialPool())

    const deps = makeCliDeps(homeDir, bundlesRoot)
    const result = await runOuroCli(["status", "--agent", "Slugger"], deps)
    const output = (deps as OuroCliDeps & { _output: string[] })._output.join("")

    expect(result).toContain("provider status: Slugger")
    expect(output).toContain("... reading selected provider credentials")
    expect(output).toContain("✓ reading selected provider credentials")
    expect(mockProviderCredentials.refreshProviderCredentialPool).toHaveBeenCalledWith("Slugger", expect.objectContaining({
      providers: ["anthropic", "minimax"],
    }))
    expect(result).toContain("inner")
    expect(result).toContain("minimax")
    expect(result).toContain("MiniMax-M2.5")
    expect(result).toContain("readiness: unknown")
    expect(result).toContain("auth-flow")
    expect(result).toContain("Slugger")
    expect(result).not.toContain("minimax-secret")
    expect(result).not.toContain("anthropic-secret")
  })

  it("ouro status --agent reads provider lanes directly from agent.json", async () => {
    emitTestEvent("provider cli status agent json lanes")
    const bundlesRoot = makeTempDir("provider-cli-status-agent-json-bundles")
    const homeDir = makeTempDir("provider-cli-status-missing-home")
    writeAgentConfig(bundlesRoot, "Slugger")

    const result = await runOuroCli(["status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("provider status: Slugger")
    expect(result).toContain("outward: anthropic / claude-opus-4-6 (agent.json)")
    expect(result).toContain("inner: anthropic / claude-opus-4-6 (agent.json)")
    expect(result).toContain("readiness: unknown")
  })

  it("ouro status --agent says why a main provider failed and which backup answers", async () => {
    emitTestEvent("provider cli status backup")
    const bundlesRoot = makeTempDir("provider-cli-status-backup-bundles")
    const homeDir = makeTempDir("provider-cli-status-backup-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeProviderCredentialPool(homeDir, credentialPool())
    recordProviderLaneReadiness({
      agentName: "Slugger",
      lane: "outward",
      provider: "anthropic",
      model: "claude-opus-4-6",
      credentialRevision: "cred_anthropic_1",
      status: "failed",
      checkedAt: NOW,
      error: "400 Your credit balance is too low",
      backup: { provider: "minimax", model: "MiniMax-M3" },
    })

    const result = await runOuroCli(["status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("readiness: failed: 400 Your credit balance is too low; answering on the backup minimax / MiniMax-M3")
  })

  it("ouro status --agent renders credential warnings without exposing secret values", async () => {
    emitTestEvent("provider cli status credential warnings")
    const bundlesRoot = makeTempDir("provider-cli-status-warning-bundles")
    const homeDir = makeTempDir("provider-cli-status-warning-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeProviderCredentialPool(homeDir, credentialPool({ providers: {} }))

    const result = await runOuroCli(["status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("credentials: missing")
    expect(result).toContain("warning: minimax has no credential record")
    expect(result).toContain("ouro auth --agent Slugger --provider minimax")
    expect(result).not.toContain("minimax-secret")
  })

  it("ouro status --agent distinguishes unloaded vault credentials from missing vault credentials", async () => {
    emitTestEvent("provider cli status unloaded credential cache")
    const bundlesRoot = makeTempDir("provider-cli-status-unloaded-cache-bundles")
    const homeDir = makeTempDir("provider-cli-status-unloaded-cache-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {
        outward: {
          status: "ready",
          provider: "minimax",
          model: "MiniMax-M2.5",
          checkedAt: NOW,
          credentialRevision: "cred_minimax_1",
          attempts: 1,
        },
      },
    }))
    writeMissingProviderCredentialPool("Slugger")

    const result = await runOuroCli(["status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("readiness: unknown")
    expect(result).toContain("credentials: not loaded in this process; run `ouro provider refresh --agent Slugger` to read the vault now")
    expect(result).not.toContain("credentials: missing")
    expect(result).not.toContain("warning: minimax has no credential record")
  })

  it("ouro status --agent renders invalid credential-pool repair guidance", async () => {
    emitTestEvent("provider cli status invalid credential pool")
    const bundlesRoot = makeTempDir("provider-cli-status-invalid-pool-bundles")
    const homeDir = makeTempDir("provider-cli-status-invalid-pool-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeUnavailableProviderCredentialPool("Slugger", "vault locked")

    const result = await runOuroCli(["status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("credentials: vault unavailable")
    expect(result).toContain("repair: ouro auth --agent Slugger --provider minimax")
    expect(result).toContain("warning: minimax cannot read credentials")
  })

  it("ouro status --agent renders unknown readiness and sparse credential provenance", async () => {
    emitTestEvent("provider cli status failed readiness sparse credentials")
    const bundlesRoot = makeTempDir("provider-cli-status-failed-readiness-bundles")
    const homeDir = makeTempDir("provider-cli-status-failed-readiness-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "github-copilot",
          model: "gpt-4o",
          source: "agent.json",
          updatedAt: NOW,
        },
        inner: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: NOW,
        },
      },
      readiness: {
        outward: {
          status: "failed",
          provider: "github-copilot",
          model: "gpt-4o",
          checkedAt: NOW,
          credentialRevision: "cred_ghc_config_only",
          error: "bad token",
        },
      },
    }))
    writeProviderCredentialPool(homeDir, credentialPool({
      providers: {
        "github-copilot": {
          provider: "github-copilot",
          revision: "cred_ghc_config_only",
          updatedAt: NOW,
          credentials: {},
          config: { baseUrl: "https://api.copilot.example.com" },
          provenance: {
            source: "manual",
            updatedAt: NOW,
          },
        },
      },
    }))

    const result = await runOuroCli(["status", "--agent", "Slugger"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("readiness: unknown")
    expect(result).toContain("credentials: present in vault (manual; cred_ghc_config_only; credentials: none; config: baseUrl)")
  })

  it("ouro check performs a live selected binding check without writing durable readiness", async () => {
    emitTestEvent("provider cli check live state")
    const bundlesRoot = makeTempDir("provider-cli-check-bundles")
    const homeDir = makeTempDir("provider-cli-check-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockImplementation(async (_provider, _config, options) => {
      await options?.onAttemptStart?.(1, 3)
      await options?.onRetry?.({
        attempt: 1,
        provider: "minimax",
        model: "MiniMax-M2.5",
        operation: "ping",
        ok: false,
        classification: "server-error",
        errorMessage: "provider busy",
        httpStatus: 529,
        willRetry: true,
        delayMs: 0,
      }, 3)
      await options?.onAttemptStart?.(2, 3)
      return {
        ok: true,
        attempts: [
          {
            attempt: 1,
            provider: "minimax",
            model: "MiniMax-M2.5",
            operation: "ping",
            ok: false,
            willRetry: true,
          },
          {
            attempt: 2,
            provider: "minimax",
            model: "MiniMax-M2.5",
            operation: "ping",
            ok: true,
            willRetry: false,
          },
        ],
      }
    })

    const deps = makeCliDeps(homeDir, bundlesRoot)
    const result = await runOuroCli(["check", "--agent", "Slugger", "--lane", "inner"], deps)

    expect(result).toContain("Slugger inner")
    expect(result).toContain("minimax")
    expect(result).toContain("MiniMax-M2.5")
    expect(result).toContain("ready")
    const output = (deps as OuroCliDeps & { _output: string[] })._output.join("\n")
    expect(output).toContain("... reading minimax credentials")
    expect(output).toContain("reading vault items for Slugger...")
    expect(output).toContain("✓ reading minimax credentials")
    expect(output).toContain("... checking minimax / MiniMax-M2.5")
    expect(output).toContain("checking minimax / MiniMax-M2.5 (attempt 1 of 3)")
    expect(output).toContain("minimax / MiniMax-M2.5: provider is busy right now; retrying now (attempt 2 of 3)")
    expect(output).toContain("checking minimax / MiniMax-M2.5 (attempt 2 of 3)")
    expect(output).toContain("✓ checking minimax / MiniMax-M2.5")
    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.readiness?.inner).toBeUndefined()
  })

  it("ouro check reports failed live readiness without persisting it", async () => {
    emitTestEvent("provider cli check failed live state")
    const bundlesRoot = makeTempDir("provider-cli-check-failed-bundles")
    const homeDir = makeTempDir("provider-cli-check-failed-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockResolvedValue({ ok: false, message: "bad key", attempts: 2 })

    const setExitCode = vi.fn()
    const result = await runOuroCli(["check", "--agent", "Slugger", "--lane", "inner"], { ...makeCliDeps(homeDir, bundlesRoot), setExitCode })

    expect(result).toContain("failed (bad key)")
    expect(setExitCode).toHaveBeenCalledWith(1)
    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.readiness?.inner).toBeUndefined()
  })

  it("ouro check reports readiness when ping results omit attempt counts", async () => {
    emitTestEvent("provider cli check no attempts")
    const bundlesRoot = makeTempDir("provider-cli-check-no-attempts-bundles")
    const homeDir = makeTempDir("provider-cli-check-no-attempts-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockResolvedValue({ ok: true, message: "ok" })

    const setExitCode = vi.fn()
    const result = await runOuroCli(["check", "--agent", "Slugger", "--lane", "inner"], { ...makeCliDeps(homeDir, bundlesRoot), setExitCode })

    expect(setExitCode).not.toHaveBeenCalled()
    expect(result).toContain("ready")
    const stateResult = readAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"))
    expect(stateResult.ok).toBe(true)
    if (!stateResult.ok) throw new Error(stateResult.error)
    expect(stateResult.state.readiness?.inner).toBeUndefined()
  })

  it("ouro check tests the provider's default model when the lane names none", async () => {
    emitTestEvent("provider cli check default model")
    const bundlesRoot = makeTempDir("provider-cli-check-default-bundles")
    const homeDir = makeTempDir("provider-cli-check-default-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    const configPath = path.join(agentRoot(bundlesRoot, "Slugger"), "agent.json")
    writeJson(configPath, { ...JSON.parse(fs.readFileSync(configPath, "utf-8")), agentFacing: { provider: "minimax", model: "" } })
    writeProviderCredentialPool(homeDir, credentialPool())
    mockPingProvider.mockResolvedValue({ ok: true, message: "ok" })

    const result = await runOuroCli(["check", "--agent", "Slugger", "--lane", "inner"], makeCliDeps(homeDir, bundlesRoot))

    expect(result).toContain("minimax / MiniMax-")
  })

  it("ouro check reports missing selected credentials without pinging", async () => {
    emitTestEvent("provider cli check missing credentials")
    const bundlesRoot = makeTempDir("provider-cli-check-missing-bundles")
    const homeDir = makeTempDir("provider-cli-check-missing-home")
    writeAgentConfig(bundlesRoot, "Slugger")
    writeAgentProviderSelectionFixture(agentRoot(bundlesRoot, "Slugger"), agentProviderSelection({
      lanes: {
        outward: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: NOW,
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "agent.json",
          updatedAt: NOW,
        },
      },
      readiness: {},
    }))
    writeProviderCredentialPool(homeDir, credentialPool({ providers: {} }))

    const setExitCode = vi.fn()
    const result = await runOuroCli(["check", "--agent", "Slugger", "--lane", "inner"], { ...makeCliDeps(homeDir, bundlesRoot), setExitCode })

    expect(setExitCode).toHaveBeenCalledWith(1)
    expect(result).toContain("Slugger inner minimax / MiniMax-M2.5: unknown")
    expect(result).toContain("ouro auth --agent Slugger --provider minimax")
    expect(mockPingProvider).not.toHaveBeenCalled()
  })

})
