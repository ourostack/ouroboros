import { beforeEach, describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as path from "path"

const providerPingMock = vi.hoisted(() => vi.fn(async () => ({ ok: true }) as const))
const refreshProviderCredentialPoolMock = vi.hoisted(() => vi.fn())

vi.mock("fs")
vi.mock("../../../heart/provider-ping", () => ({
  pingProvider: (provider: string, config: Record<string, unknown>, options?: Record<string, unknown>) =>
    providerPingMock(provider, config, options),
}))
vi.mock("../../../heart/provider-credentials", () => ({
  providerCredentialMachineHomeDir: (homeDir?: string) => homeDir ?? "/home/test",
  refreshProviderCredentialPool: (...args: unknown[]) => refreshProviderCredentialPoolMock(...args),
}))

import { checkAgentConfig, checkAgentConfigWithProviderHealth, isTransientVaultError } from "../../../heart/daemon/agent-config-check"
import { createProviderReadinessPreparationFailure } from "../../../heart/daemon/daemon-bootstrap-startup"

const mockReadFileSync = vi.mocked(fs.readFileSync)
const mockExistsSync = vi.mocked(fs.existsSync)
const mockWriteFileSync = vi.mocked(fs.writeFileSync)

const BUNDLES = "/bundles"

function agentJson(overrides: Record<string, unknown> = {}): string {
  return JSON.stringify({
    humanFacing: { provider: "anthropic", model: "claude-opus-4-6" },
    agentFacing: { provider: "anthropic", model: "claude-opus-4-6" },
    ...overrides,
  })
}

function providerRecord(provider: string, fields: {
  credentials?: Record<string, unknown>
  config?: Record<string, unknown>
}): Record<string, unknown> {
  return {
    provider,
    revision: `cred_${provider.replace(/[^a-z]/g, "_")}`,
    updatedAt: "2026-04-12T22:30:00.000Z",
    credentials: fields.credentials ?? {},
    config: fields.config ?? {},
    provenance: {
      source: "manual",
      updatedAt: "2026-04-12T22:30:00.000Z",
    },
  }
}

function credentialPool(providers: Record<string, Record<string, unknown>>) {
  return {
    ok: true,
    poolPath: "vault:myagent:providers/*",
    pool: {
      schemaVersion: 1,
      updatedAt: "2026-04-12T22:30:00.000Z",
      providers,
    },
  } as const
}

function mockAgentConfigFixture(input: {
  agentConfig?: string
} = {}): void {
  mockExistsSync.mockImplementation((filePath: fs.PathLike) => String(filePath).endsWith("/agent.json"))
  mockReadFileSync.mockImplementation((filePath: fs.PathOrFileDescriptor) => {
    const p = String(filePath)
    if (p === path.join(BUNDLES, "myagent.ouro", "agent.json")) {
      return input.agentConfig ?? agentJson()
    }
    throw Object.assign(new Error(`ENOENT: ${p}`), { code: "ENOENT" })
  })
}

describe("checkAgentConfig", () => {
  beforeEach(() => {
    vi.clearAllMocks()
    mockExistsSync.mockReturnValue(false)
    refreshProviderCredentialPoolMock.mockResolvedValue(credentialPool({
      anthropic: providerRecord("anthropic", { credentials: { setupToken: "tok" } }),
    }))
    providerPingMock.mockResolvedValue({ ok: true })
  })

  it("returns ok when both facing configs are present", () => {
    mockReadFileSync.mockReturnValueOnce(agentJson())

    expect(checkAgentConfig("myagent", BUNDLES)).toEqual({ ok: true })
  })

  it("returns error when agent.json is missing", () => {
    mockReadFileSync.mockImplementationOnce(() => { throw new Error("ENOENT") })

    const result = checkAgentConfig("myagent", BUNDLES)
    expect(result.ok).toBe(false)
    expect(result.error).toContain("agent.json not found")
    expect(result.fix).toContain("ouro hatch")
  })

  it("returns error when agent.json is invalid JSON", () => {
    mockReadFileSync.mockReturnValueOnce("not json{{{")

    const result = checkAgentConfig("myagent", BUNDLES)
    expect(result.ok).toBe(false)
    expect(result.error).toContain("invalid JSON")
  })

  it("returns ok when agent is disabled", () => {
    mockReadFileSync.mockReturnValueOnce(JSON.stringify({ enabled: false }))

    expect(checkAgentConfig("myagent", BUNDLES)).toEqual({ ok: true })
  })

  it("reads the lanes under ouro-v2's names", () => {
    mockReadFileSync.mockReturnValueOnce(agentJson({
      humanFacing: undefined, agentFacing: undefined,
      outward: { provider: "anthropic", model: "claude-opus-4-6" },
      inner: { provider: "anthropic", model: "claude-opus-4-6" },
    }))

    expect(checkAgentConfig("myagent", BUNDLES)).toMatchObject({ ok: true })
  })

  it("requires explicit humanFacing and agentFacing provider blocks", () => {
    mockReadFileSync.mockReturnValueOnce(JSON.stringify({ provider: "minimax" }))

    const result = checkAgentConfig("myagent", BUNDLES)
    expect(result.ok).toBe(false)
    expect(result.error).toContain("missing humanFacing.provider")
  })

  it("returns error for unknown facing providers", () => {
    mockReadFileSync.mockReturnValueOnce(agentJson({ humanFacing: { provider: "fake-provider" } }))

    const result = checkAgentConfig("myagent", BUNDLES)
    expect(result.ok).toBe(false)
    expect(result.error).toContain("Unknown provider 'fake-provider'")
  })

  it("returns error when a facing provider is blank", () => {
    mockReadFileSync.mockReturnValueOnce(agentJson({ humanFacing: { provider: "", model: "claude-opus-4-6" } }))

    const result = checkAgentConfig("myagent", BUNDLES)
    expect(result.ok).toBe(false)
    expect(result.error).toContain("missing humanFacing.provider")
  })

  it("defaults a missing facing model to the provider default", () => {
    mockReadFileSync.mockReturnValueOnce(agentJson({ humanFacing: { provider: "anthropic" } }))

    expect(checkAgentConfig("myagent", BUNDLES)).toEqual({ ok: true })
  })

  it("returns error when agentFacing provider is missing", () => {
    mockReadFileSync.mockReturnValueOnce(JSON.stringify({
      humanFacing: { provider: "anthropic", model: "claude-opus-4-6" },
    }))

    const result = checkAgentConfig("myagent", BUNDLES)
    expect(result.ok).toBe(false)
    expect(result.error).toContain("missing agentFacing.provider")
  })

  it("reads only agent.json during structural validation", () => {
    mockReadFileSync.mockReturnValueOnce(agentJson())

    checkAgentConfig("myagent", BUNDLES)

    expect(mockReadFileSync).toHaveBeenCalledOnce()
    expect(mockReadFileSync).toHaveBeenCalledWith(
      path.join(BUNDLES, "myagent.ouro", "agent.json"),
      "utf-8",
    )
  })

  it("allows policy-only privateRuntime config", () => {
    mockReadFileSync.mockReturnValueOnce(agentJson({
      privateRuntime: { autoStart: false },
    }))

    expect(checkAgentConfig("myagent", BUNDLES)).toEqual({ ok: true })
    expect(refreshProviderCredentialPoolMock).not.toHaveBeenCalled()
    expect(providerPingMock).not.toHaveBeenCalled()
  })

  it.each([
    ["null", null],
    ["boolean", true],
    ["array", []],
  ])("rejects %s privateRuntime config", (_label, privateRuntime) => {
    mockReadFileSync.mockReturnValueOnce(agentJson({ privateRuntime }))

    const result = checkAgentConfig("myagent", BUNDLES)

    expect(result.ok).toBe(false)
    expect(result.error).toContain("privateRuntime must be an object")
    expect(result.fix).toContain("ouro use --agent myagent --lane inner")
    expect(refreshProviderCredentialPoolMock).not.toHaveBeenCalled()
    expect(providerPingMock).not.toHaveBeenCalled()
  })

  it.each([
    ["provider only", { provider: "minimax" }],
    ["model only", { model: "abab6.5s-chat" }],
    ["provider and model", { provider: "minimax", model: "abab6.5s-chat" }],
  ])("rejects %s selection inside privateRuntime config", (_label, privateRuntime) => {
    mockReadFileSync.mockReturnValueOnce(agentJson({
      privateRuntime: {
        autoStart: true,
        ...privateRuntime,
      },
    }))

    const result = checkAgentConfig("myagent", BUNDLES)

    expect(result.ok).toBe(false)
    expect(result.error).toContain("privateRuntime")
    expect(result.error).toMatch(/provider|model/)
    expect(result.fix).toContain("ouro use --agent myagent --lane inner")
    expect(refreshProviderCredentialPoolMock).not.toHaveBeenCalled()
    expect(providerPingMock).not.toHaveBeenCalled()
  })
})

describe("checkAgentConfigWithProviderHealth", () => {
  beforeEach(() => {
    vi.clearAllMocks()
    providerPingMock.mockResolvedValue({ ok: true })
    mockAgentConfigFixture()
    refreshProviderCredentialPoolMock.mockResolvedValue(credentialPool({
      anthropic: providerRecord("anthropic", { credentials: { setupToken: "tok" } }),
    }))
  })

  it("live-checks selected providers from agent.json using vault credentials", async () => {
    const pingProvider = vi.fn(async () => ({ ok: true }) as const)
    mockAgentConfigFixture({
      agentConfig: agentJson({
        humanFacing: { provider: "anthropic", model: "claude-opus-4-6" },
        agentFacing: { provider: "github-copilot", model: "claude-sonnet-4.6" },
      }),
    })
    refreshProviderCredentialPoolMock.mockResolvedValue(credentialPool({
      anthropic: providerRecord("anthropic", { credentials: { setupToken: "tok" } }),
      "github-copilot": providerRecord("github-copilot", {
        credentials: { githubToken: "gh" },
        config: { baseUrl: "https://copilot.example" },
      }),
      minimax: providerRecord("minimax", { credentials: { apiKey: "unselected" } }),
    }))

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider })

    expect(result).toMatchObject({ ok: true })
    expect(refreshProviderCredentialPoolMock).toHaveBeenCalledWith("myagent", expect.objectContaining({
      providers: ["anthropic", "github-copilot"],
      preserveCachedOnFailure: true,
    }))
    expect(pingProvider).toHaveBeenCalledTimes(2)
    expect(pingProvider).toHaveBeenCalledWith("anthropic", { setupToken: "tok" }, expect.objectContaining({ model: "claude-opus-4-6" }))
    expect(pingProvider).toHaveBeenCalledWith("github-copilot", { githubToken: "gh", baseUrl: "https://copilot.example" }, expect.objectContaining({ model: "claude-sonnet-4.6" }))
    expect(pingProvider).not.toHaveBeenCalledWith("minimax", expect.anything())
  })

  it("skips live provider checks when the agent is disabled", async () => {
    mockAgentConfigFixture({ agentConfig: agentJson({ enabled: false }) })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: providerPingMock as any })

    expect(result).toEqual({ ok: true })
    expect(refreshProviderCredentialPoolMock).not.toHaveBeenCalled()
    expect(providerPingMock).not.toHaveBeenCalled()
  })

  it("dedupes live provider checks when both lanes share provider, model, and credential revision", async () => {
    const pingProvider = vi.fn(async () => ({ ok: true }) as const)

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider })

    expect(result).toMatchObject({ ok: true })
    expect(refreshProviderCredentialPoolMock).toHaveBeenCalledWith("myagent", expect.objectContaining({
      providers: ["anthropic"],
      preserveCachedOnFailure: true,
    }))
    expect(pingProvider).toHaveBeenCalledOnce()
    expect(pingProvider).toHaveBeenCalledWith("anthropic", { setupToken: "tok" }, expect.objectContaining({ model: "claude-opus-4-6" }))
  })

  it("passes caller-specified provider ping options to the shared live check", async () => {
    const pingProvider = vi.fn(async () => ({ ok: true }) as const)

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, {
      pingProvider,
      providerPingOptions: {
        attemptPolicy: { maxAttempts: 1, baseDelayMs: 0, backoffMultiplier: 2 },
        timeoutMs: 5_000,
      },
    })

    expect(result).toMatchObject({ ok: true })
    expect(pingProvider).toHaveBeenCalledWith("anthropic", { setupToken: "tok" }, expect.objectContaining({
      model: "claude-opus-4-6",
      attemptPolicy: { maxAttempts: 1, baseDelayMs: 0, backoffMultiplier: 2 },
      timeoutMs: 5_000,
    }))
  })

  it("starts distinct live provider checks in parallel", async () => {
    let releaseFirst!: () => void
    const firstPingGate = new Promise<void>((resolve) => {
      releaseFirst = resolve
    })
    const started: string[] = []
    mockAgentConfigFixture({
      agentConfig: agentJson({
        humanFacing: { provider: "anthropic", model: "claude-opus-4-6" },
        agentFacing: { provider: "github-copilot", model: "claude-sonnet-4.6" },
      }),
    })
    refreshProviderCredentialPoolMock.mockResolvedValue(credentialPool({
      anthropic: providerRecord("anthropic", { credentials: { setupToken: "tok" } }),
      "github-copilot": providerRecord("github-copilot", {
        credentials: { githubToken: "gh" },
        config: { baseUrl: "https://copilot.example" },
      }),
    }))
    const pingProvider = vi.fn(async (provider: string) => {
      started.push(provider)
      if (provider === "anthropic") {
        await firstPingGate
      }
      return { ok: true } as const
    })

    const resultPromise = checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider })
    await Promise.resolve()
    await Promise.resolve()

    expect(started).toEqual(["anthropic", "github-copilot"])

    releaseFirst()
    await expect(resultPromise).resolves.toMatchObject({ ok: true })
  })

  it("uses the default live provider ping when no ping dependency is supplied", async () => {
    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES)

    expect(result).toMatchObject({ ok: true })
    expect(providerPingMock).toHaveBeenCalledOnce()
    expect(providerPingMock).toHaveBeenCalledWith("anthropic", { setupToken: "tok" }, expect.objectContaining({ model: "claude-opus-4-6" }))
  })

  it("fails before pinging when selected credentials are missing from the agent vault", async () => {
    const pingProvider = vi.fn(async () => ({ ok: true }) as const)
    refreshProviderCredentialPoolMock.mockResolvedValue(credentialPool({}))

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider })

    expect(result.ok).toBe(false)
    expect(result.error).toContain("has no credentials in myagent's vault")
    expect(result.fix).toBe("Run 'ouro auth --agent myagent --provider anthropic' to authenticate.")
    expect(pingProvider).not.toHaveBeenCalled()
  })

  it("treats a missing credential pool as missing selected credentials", async () => {
    const pingProvider = vi.fn(async () => ({ ok: true }) as const)
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "missing",
      poolPath: "vault:myagent:providers/*",
      error: "provider credentials have not been loaded from vault",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider })

    expect(result.ok).toBe(false)
    expect(result.error).toContain("has no credentials in myagent's vault")
    expect(result.fix).toContain("ouro auth --agent myagent --provider anthropic")
    expect(pingProvider).not.toHaveBeenCalled()
  })

  it("fails when the agent vault cannot be read", async () => {
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "unavailable",
      poolPath: "vault:myagent:providers/*",
      error: "Ouro credential vault is locked on this machine for myagent.\n\nRun `ouro vault unlock --agent myagent`.",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: providerPingMock as any })

    expect(result.ok).toBe(false)
    expect(result.error).toContain("cannot read provider credentials")
    expect(result.error).toContain("credential vault is locked on this machine")
    expect(result.error).not.toContain("Run `ouro vault unlock")
    expect(result.fix).toBe("Run 'ouro vault unlock --agent myagent' or 'ouro vault replace --agent myagent' if the secret is lost.")
    expect(result.fix).not.toContain("ouro auth")
  })

  it("tells the user to rewrite credentials when the agent vault record is invalid", async () => {
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "invalid",
      poolPath: "vault:myagent:providers/*",
      error: "provider credential JSON is malformed",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: providerPingMock as any })

    expect(result.ok).toBe(false)
    expect(result.error).toContain("cannot read provider credentials from myagent's vault")
    expect(result.error).toContain("provider credential JSON is malformed")
    expect(result.fix).toContain("ouro auth --agent myagent --provider anthropic")
    expect(result.fix).toContain("rewrite this provider credential")
    expect(result.fix).toContain("ouro up")
    expect(result.fix).not.toContain("ouro vault unlock")
  })

  it("treats an unclassified unavailable vault error as a self-recovering outage, not a request to unlock", async () => {
    for (const error of ["temporary vault service outage", "failed to read vault unlock secret from macOS Keychain: User interaction is not allowed."]) {
      refreshProviderCredentialPoolMock.mockResolvedValue({ ok: false, reason: "unavailable", poolPath: "vault:myagent:providers/*", error })

      const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: providerPingMock as any })

      expect(result.ok).toBe(false)
      expect(result.error).toContain(error)
      expect(result.vaultUnreachable).toBe(true)
      expect(result.fix).not.toContain("ouro vault unlock")
      expect(result.fix).not.toContain("ouro vault replace")
      expect(result.issue).toBeUndefined()
    }
  })

  it("keeps a server rejection of the saved unlock secret loud and human-directed", async () => {
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "unavailable",
      poolPath: "vault:myagent:providers/*",
      error: "bw CLI rejected the saved vault unlock secret for this machine",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: providerPingMock as any })

    expect(result.ok).toBe(false)
    expect(result.vaultUnreachable).toBeUndefined()
    expect(result.fix).toContain("ouro vault unlock --agent myagent")
  })

  it("reports a broken local vault CLI without proposing vault replacement or exposing subprocess output", async () => {
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "unavailable",
      poolPath: "vault:myagent:providers/*",
      error: "bw CLI error: Error: Cannot find module '../internals/hidden-keys'\nRequire stack:\n/private/local-install/core-js/internal-state.js\nprivate-diagnostic-value",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES)

    expect(result.ok).toBe(false)
    expect(result.issue).toMatchObject({
      kind: "generic",
      severity: "blocked",
      summary: "myagent: local Bitwarden CLI installation is incomplete (missing Node.js module)",
      actions: [expect.objectContaining({ actor: "agent-runnable", command: "ouro doctor" })],
    })
    expect(result.fix).not.toMatch(/ouro vault (unlock|replace|recover)|ouro auth/)
    const failure = createProviderReadinessPreparationFailure([result.issue!])
    expect(failure.message).toContain("local Bitwarden CLI installation is incomplete")
    expect(failure.message).toContain("agent-runnable: ouro doctor")
    expect(result.fix).toContain("bundled")
    expect(result.fix).toContain("does not validate")
    expect(failure.message).not.toMatch(/private-diagnostic-value|hidden-keys|private\/local-install/)
    expect(providerPingMock).not.toHaveBeenCalled()
  })

  it("does not classify a remote missing-module message as a broken local vault CLI", async () => {
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "unavailable",
      poolPath: "vault:myagent:providers/*",
      error: "vault service: Cannot find module 'handler'",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES)

    expect(result.issue).toBeUndefined()
  })

  it("keeps an unconfigured vault distinct from a broken CLI installation", async () => {
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "unavailable",
      poolPath: "vault:myagent:providers/*",
      error: "credential vault is not configured in /bundles/myagent.ouro/agent.json",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES)

    expect(result.issue?.kind).toBe("vault-unconfigured")
    expect(result.fix).toContain("ouro vault create --agent myagent")
  })

  it("classifies timeout errors as transient and suggests retry instead of unlock/replace/recover", async () => {
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "unavailable",
      poolPath: "vault:myagent:providers/*",
      error: "bw CLI error: list items timed out while waiting for a vault response",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: providerPingMock as any })

    expect(result.ok).toBe(false)
    expect(result.error).toContain("timed out")
    expect(result.fix).toContain("usually resolves on retry")
    expect(result.fix).toContain("ouro up")
    expect(result.fix).not.toContain("ouro vault unlock")
    expect(result.fix).not.toContain("ouro vault replace")
    expect(result.fix).not.toContain("ouro vault recover")
    expect(result.issue).toBeUndefined()
  })

  it("classifies econnrefused errors as transient and suggests retry", async () => {
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "unavailable",
      poolPath: "vault:myagent:providers/*",
      error: "connect ECONNREFUSED 127.0.0.1:8087",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: providerPingMock as any })

    expect(result.ok).toBe(false)
    expect(result.fix).toContain("usually resolves on retry")
    expect(result.fix).toContain("ouro up")
    expect(result.fix).not.toContain("ouro vault unlock")
    expect(result.issue).toBeUndefined()
    expect(result.vaultUnreachable).toBe(true)
  })

  it("does not flag a locked vault or an auth rejection as unreachable", async () => {
    for (const error of ["ouro credential vault is locked on this machine", "Invalid master password"]) {
      refreshProviderCredentialPoolMock.mockResolvedValue({ ok: false, reason: "unavailable", poolPath: "vault:myagent:providers/*", error })
      const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: providerPingMock as any })
      expect(result.ok).toBe(false)
      expect(result.vaultUnreachable).toBeUndefined()
    }
  })

  it("classifies DNS and connection reset failures as an unreachable vault", () => {
    for (const error of ["getaddrinfo ENOTFOUND vault.ouro.bot", "read ECONNRESET", "getaddrinfo EAI_AGAIN vault.ouro.bot", "connect EHOSTUNREACH 1.2.3.4:443"]) {
      expect(isTransientVaultError(error)).toBe(true)
    }
    expect(isTransientVaultError("Invalid master password")).toBe(false)
  })

  it("classifies socket hang up errors as transient and suggests retry", async () => {
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "unavailable",
      poolPath: "vault:myagent:providers/*",
      error: "socket hang up",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: providerPingMock as any })

    expect(result.ok).toBe(false)
    expect(result.fix).toContain("usually resolves on retry")
    expect(result.fix).not.toContain("ouro vault unlock")
    expect(result.issue).toBeUndefined()
  })

  it("classifies ETIMEDOUT errors as transient and suggests retry", async () => {
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "unavailable",
      poolPath: "vault:myagent:providers/*",
      error: "connect ETIMEDOUT 10.0.0.1:443",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: providerPingMock as any })

    expect(result.ok).toBe(false)
    expect(result.fix).toContain("usually resolves on retry")
    expect(result.fix).not.toContain("ouro vault unlock")
    expect(result.issue).toBeUndefined()
  })

  it("still classifies vault locked errors correctly after transient check is added", async () => {
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: false,
      reason: "unavailable",
      poolPath: "vault:myagent:providers/*",
      error: "Ouro credential vault is locked on this machine for myagent.",
    })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: providerPingMock as any })

    expect(result.ok).toBe(false)
    expect(result.error).toContain("credential vault is locked")
    expect(result.fix).toContain("ouro vault unlock --agent myagent")
    expect(result.issue).toBeDefined()
  })

  it("returns a provider-specific failure when ping fails", async () => {
    const pingProvider = vi.fn(async () => ({
      ok: false,
      classification: "usage-limit",
      message: "quota exceeded",
    }) as const)

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider })

    expect(result.ok).toBe(false)
    expect(result.error).toContain("outward provider anthropic")
    expect(result.error).toContain("quota exceeded")
    expect(result.fix).toBe(
      "anthropic is out of credit or over its usage limit. Add credit or wait for the limit to reset, then run 'ouro up' again. Or run 'ouro use --agent myagent --lane outward --provider <provider> --model <model>' to choose another provider/model for this lane.",
    )
  })

  it("still recommends provider auth when the live ping says credentials are invalid", async () => {
    const pingProvider = vi.fn(async () => ({
      ok: false,
      classification: "auth-failure",
      message: "401 invalid API key",
    }) as const)

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider })

    expect(result.ok).toBe(false)
    expect(result.error).toContain("401 invalid API key")
    expect(result.fix).toBe(
      "Run 'ouro auth --agent myagent --provider anthropic' to refresh credentials, or run 'ouro use --agent myagent --lane outward --provider <provider> --model <model>' to choose another provider/model for this lane.",
    )
  })

  it("can live-check without recording readiness for orientation-only probes", async () => {
    const pingProvider = vi.fn(async () => ({
      ok: false,
      classification: "network-error",
      message: "provider ping timed out after 5000ms",
      attempts: [],
    }) as const)

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, {
      pingProvider,
      recordReadiness: false,
    })

    expect(result.ok).toBe(false)
    expect(result.error).toContain("provider ping timed out after 5000ms")
    expect(mockWriteFileSync).not.toHaveBeenCalled()
  })

  it("does not write readiness for a successful orientation-only probe", async () => {
    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { recordReadiness: false })

    expect(result.ok).toBe(true)
    expect(mockWriteFileSync).not.toHaveBeenCalled()
  })

  it("records successful readiness when ping results omit attempt records", async () => {
    const pingProvider = vi.fn(async () => ({ ok: true }) as const)

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider })

    expect(result.ok).toBe(true)
    expect(mockWriteFileSync).toHaveBeenCalledWith(
      "/bundles/myagent.ouro/state/providers/readiness.json",
      expect.not.stringContaining("\"attempts\""),
      "utf-8",
    )
  })

  it("records successful readiness attempt counts", async () => {
    const pingProvider = vi.fn(async () => ({
      ok: true,
      attempts: [
        { attempt: 1, provider: "anthropic", model: "claude-opus-4-6", operation: "ping", ok: false, willRetry: true },
        { attempt: 2, provider: "anthropic", model: "claude-opus-4-6", operation: "ping", ok: true, willRetry: false },
      ],
    }) as const)

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider })

    expect(result.ok).toBe(true)
    expect(mockWriteFileSync).toHaveBeenCalledWith(
      "/bundles/myagent.ouro/state/providers/readiness.json",
      expect.stringContaining("\"attempts\": 2"),
      "utf-8",
    )
  })

  it("returns structural config errors before live health checks", async () => {
    const pingProvider = vi.fn(async () => ({ ok: true }) as const)
    mockReadFileSync.mockImplementationOnce(() => { throw new Error("ENOENT") })

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider })

    expect(result.ok).toBe(false)
    expect(result.error).toContain("agent.json not found")
    expect(pingProvider).not.toHaveBeenCalled()
  })

  it("threads onProgress callback to refreshProviderCredentialPool", async () => {
    const onProgress = vi.fn()
    const pingProvider = vi.fn(async () => ({ ok: true }) as const)

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider, onProgress })

    expect(result).toMatchObject({ ok: true })
    const callArgs = refreshProviderCredentialPoolMock.mock.calls[0]
    expect(callArgs?.[0]).toBe("myagent")
    expect(callArgs?.[1]).toEqual(expect.objectContaining({
      onProgress: expect.any(Function),
      providers: ["anthropic"],
      preserveCachedOnFailure: true,
    }))

    const refreshProgress = callArgs?.[1]?.onProgress as ((message: string) => void) | undefined
    expect(refreshProgress).toBeDefined()
    refreshProgress?.("reading vault items for myagent...")
    refreshProgress?.("reading anthropic credentials...")
    refreshProgress?.("parsing provider credentials...")
    refreshProgress?.("unrecognized private vault diagnostic")

    expect(onProgress).toHaveBeenCalledWith("myagent: opening saved provider credentials in the vault")
    expect(onProgress).toHaveBeenCalledWith("myagent: reading saved anthropic credentials")
    expect(onProgress).toHaveBeenCalledWith("myagent: organizing saved provider credentials")
    expect(onProgress).not.toHaveBeenCalledWith(expect.stringContaining("private vault diagnostic"))
  })

  it("does not pass onProgress when not provided in deps (backward compat)", async () => {
    const pingProvider = vi.fn(async () => ({ ok: true }) as const)

    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider })

    expect(result).toMatchObject({ ok: true })
    // refreshProviderCredentialPool should be called without onProgress in options
    const callArgs = refreshProviderCredentialPoolMock.mock.calls[0]
    expect(callArgs[0]).toBe("myagent")
    // Second arg should either be undefined or not have onProgress
    if (callArgs[1]) {
      expect(callArgs[1].onProgress).toBeUndefined()
    }
  })
})

describe("asking the backups when a main provider fails", () => {
  const spent = { ok: false, classification: "usage-limit", message: "400 Your credit balance is too low" } as const
  const M3 = { provider: "minimax", model: "MiniMax-M3" }
  const lanes = { humanFacing: { provider: "anthropic", model: "opus" }, agentFacing: { provider: "anthropic", model: "sonnet" } }

  /** Runs the check with these answers by "provider/model"; an entry left out has spent its credit. */
  async function check(config: Record<string, unknown>, answers: Record<string, unknown> = {}, tryBackups = true) {
    mockAgentConfigFixture({ agentConfig: agentJson({ ...lanes, ...config }) })
    const pingProvider = vi.fn(async (provider: string, _config: unknown, options?: { model?: string }) => answers[`${provider}/${options?.model}`] ?? spent)
    const result = await checkAgentConfigWithProviderHealth("myagent", BUNDLES, { pingProvider: pingProvider as never, tryBackups })
    return { result, asked: pingProvider.mock.calls.map(([provider, , options]) => `${provider}/${options?.model}`) }
  }

  beforeEach(() => {
    vi.clearAllMocks()
    refreshProviderCredentialPoolMock.mockResolvedValue(credentialPool({
      anthropic: providerRecord("anthropic", { credentials: { setupToken: "tok" } }),
      minimax: providerRecord("minimax", { credentials: { apiKey: "key" } }),
    }))
  })

  it("names the backup that answers beside the provider that failed, and records it for each lane", async () => {
    const { result, asked } = await check({ providerFallback: [M3] }, { "minimax/MiniMax-M3": { ok: true } })
    expect(result).toMatchObject({ ok: false, providerFailure: true, error: expect.stringContaining("credit balance is too low"), backup: M3 })
    expect(asked).toEqual(["anthropic/opus", "anthropic/sonnet", "minimax/MiniMax-M3"])
    // The backup's key is read after the main one fails, on its own: the pool read fails whole when any asked-for key is missing.
    expect(refreshProviderCredentialPoolMock.mock.calls.map((call) => call[1])).toEqual([
      expect.objectContaining({ providers: ["anthropic"] }),
      { providers: ["minimax"], skipCache: true },
    ])
    const written = mockWriteFileSync.mock.calls.map((call) => String(call[1])).join("")
    expect(written.match(/"provider": "minimax"/g)?.length).toBeGreaterThanOrEqual(2)
  })

  it("lets the other lane stand in when it answers, without asking the fallbacks", async () => {
    const { result, asked } = await check({ providerFallback: [M3] }, { "anthropic/sonnet": { ok: true } })
    expect(result.backup).toEqual({ provider: "anthropic", model: "sonnet" })
    expect(asked).toEqual(["anthropic/opus", "anthropic/sonnet"])
  })

  it("says so when no backup answers, or the backup has no credentials", async () => {
    expect((await check({ providerFallback: [M3] })).result).toMatchObject({ ok: false, backupsFailed: true })
    for (const missing of [{ ok: false, reason: "missing", poolPath: "vault:myagent:providers/*", error: "missing" }, credentialPool({})]) {
      refreshProviderCredentialPoolMock.mockResolvedValueOnce(credentialPool({ anthropic: providerRecord("anthropic", {}) })).mockResolvedValueOnce(missing)
      const { result, asked } = await check({ providerFallback: [M3] }, { "minimax/MiniMax-M3": { ok: true } })
      expect(result).toMatchObject({ backupsFailed: true })
      expect(asked).not.toContain("minimax/MiniMax-M3")
    }
  })

  it("has no backup for a failure turns don't fall back on", async () => {
    const malformed = { ok: false, classification: "unknown", message: "400 malformed request" }
    const { result } = await check({ providerFallback: [M3] }, { "anthropic/opus": malformed, "anthropic/sonnet": malformed, "minimax/MiniMax-M3": { ok: true } })
    expect(result.providerFailure).toBe(true)
    expect(result).not.toHaveProperty("backup")
    expect(result).not.toHaveProperty("backupsFailed")
  })

  it.each([
    ["the caller didn't ask for backups", { providerFallback: [M3] }, false],
    ["the agent lists none", {}, true],
    ["the entries can't be used", { providerFallback: [null, { provider: "nobody", model: "x" }, { provider: "minimax" }, { model: "x" }] }, true],
  ])("asks only the main providers when %s", async (_why, config, tryBackups) => {
    const { result, asked } = await check(config, { "minimax/MiniMax-M3": { ok: true } }, tryBackups)
    expect(asked).toEqual(["anthropic/opus", "anthropic/sonnet"])
    expect(result).not.toHaveProperty("backup")
    expect(result).not.toHaveProperty("backupsFailed")
  })
})
