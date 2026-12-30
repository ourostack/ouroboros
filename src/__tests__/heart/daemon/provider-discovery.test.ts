import { beforeEach, describe, expect, it, vi } from "vitest"
import type { AgentProvider } from "../../../heart/identity"
import type { PingResult } from "../../../heart/provider-ping"
import type { ProviderCredentialPoolReadResult } from "../../../heart/provider-credentials"

const mockProviderCredentials = vi.hoisted(() => ({
  refreshProviderCredentialPool: vi.fn(),
}))

vi.mock("../../../heart/provider-credentials", async () => {
  const actual = await vi.importActual<typeof import("../../../heart/provider-credentials")>("../../../heart/provider-credentials")
  return {
    ...actual,
    refreshProviderCredentialPool: mockProviderCredentials.refreshProviderCredentialPool,
  }
})

const mockEmitNervesEvent = vi.fn()
vi.mock("../../../nerves/runtime", () => ({
  emitNervesEvent: (...args: unknown[]) => mockEmitNervesEvent(...args),
}))

import { completeEnvDiscoveredCredentials, describeDiscoveredCredentialSource, discoverInstalledAgentCredentials, discoverWorkingProvider, guideCanOfferOnV2, scanEnvVarCredentials } from "../../../heart/daemon/provider-discovery"

function emitTestEvent(testName: string): void {
  mockEmitNervesEvent({
    component: "test",
    event: "test.case",
    message: testName,
    meta: {},
  })
}

function okPool(
  providers: ProviderCredentialPoolReadResult extends { ok: true; pool: infer Pool }
    ? Pool["providers"]
    : never,
): ProviderCredentialPoolReadResult {
  return {
    ok: true,
    poolPath: "vault:slugger:providers/*",
    pool: {
      schemaVersion: 1,
      updatedAt: "2026-04-13T00:00:00.000Z",
      providers,
    },
  }
}

describe("scanEnvVarCredentials", () => {
  it("returns empty array when no env vars match", () => {
    emitTestEvent("scan env empty")
    const result = scanEnvVarCredentials({})
    expect(result).toEqual([])
  })

  it("discovers anthropic credentials from ANTHROPIC_API_KEY", () => {
    emitTestEvent("scan env anthropic")
    const result = scanEnvVarCredentials({ ANTHROPIC_API_KEY: "sk-test" })
    expect(result).toHaveLength(1)
    expect(result[0].provider).toBe("anthropic")
    expect(result[0].credentials).toEqual({ setupToken: "sk-test" })
    expect(result[0].agentName).toBe("env")
  })

  it("discovers azure credentials from multiple env vars", () => {
    emitTestEvent("scan env azure")
    const result = scanEnvVarCredentials({
      AZURE_OPENAI_API_KEY: "az-key",
      AZURE_OPENAI_ENDPOINT: "https://example.openai.azure.com",
      AZURE_OPENAI_DEPLOYMENT: "gpt-4o",
    })
    expect(result.find((c) => c.provider === "azure")).toMatchObject({
      credentials: {
        apiKey: "az-key",
        endpoint: "https://example.openai.azure.com",
        deployment: "gpt-4o",
      },
    })
  })
})

describe("completeEnvDiscoveredCredentials", () => {
  it("adds the Copilot endpoint to a token-only github-copilot credential so its ping can pass", async () => {
    const [copilot] = scanEnvVarCredentials({ GH_TOKEN: "gho_env" })
    const discover = vi.fn(async () => "https://api.individual.githubcopilot.com")

    const [completed] = await completeEnvDiscoveredCredentials([copilot], discover)

    expect(discover).toHaveBeenCalledWith("gho_env")
    expect(completed.credentials).toEqual({ githubToken: "gho_env", baseUrl: "https://api.individual.githubcopilot.com" })
    expect(completed.providerConfig.baseUrl).toBe("https://api.individual.githubcopilot.com")
  })

  it("drops a github-copilot credential whose endpoint can't be discovered", async () => {
    const creds = scanEnvVarCredentials({ GH_TOKEN: "gho_env", ANTHROPIC_API_KEY: "sk-test" })

    const errorResult = await completeEnvDiscoveredCredentials(creds, async () => {
      throw new Error("GitHub Copilot endpoint discovery failed (HTTP 401).")
    })
    const nonErrorResult = await completeEnvDiscoveredCredentials(creds, async () => {
      throw "offline"
    })

    expect(errorResult.map((cred) => cred.provider)).toEqual(["anthropic"])
    expect(nonErrorResult.map((cred) => cred.provider)).toEqual(["anthropic"])
  })

  it("leaves other providers and already-complete Copilot credentials alone", async () => {
    const discover = vi.fn(async () => "https://unused.example.com")
    const complete = {
      provider: "github-copilot" as const,
      agentName: "env",
      credentials: { githubToken: "gho_env" },
      providerConfig: { baseUrl: "https://api.copilot.example.com" },
    }
    const tokenless = { provider: "github-copilot" as const, agentName: "env", credentials: {}, providerConfig: {} }
    const anthropic = scanEnvVarCredentials({ ANTHROPIC_API_KEY: "sk-test" })[0]

    expect(await completeEnvDiscoveredCredentials([complete, tokenless, anthropic], discover)).toEqual([complete, tokenless, anthropic])
    expect(discover).not.toHaveBeenCalled()
  })
})

describe("discoverWorkingProvider", () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  it("returns null when the agent vault cannot be read", async () => {
    emitTestEvent("discover vault unavailable")
    mockProviderCredentials.refreshProviderCredentialPool.mockResolvedValue({
      ok: false,
      reason: "unavailable",
      poolPath: "vault:slugger:providers/*",
      error: "vault locked",
    })

    const result = await discoverWorkingProvider({
      agentName: "slugger",
      pingProvider: vi.fn(),
    })

    expect(result).toBeNull()
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.provider_discovery_none",
      meta: expect.objectContaining({ agentName: "slugger", reason: "unavailable" }),
    }))
  })

  it("returns null when the vault has no provider credentials", async () => {
    emitTestEvent("discover no vault credentials")
    mockProviderCredentials.refreshProviderCredentialPool.mockResolvedValue(okPool({}))

    const result = await discoverWorkingProvider({
      agentName: "slugger",
      pingProvider: vi.fn(),
    })

    expect(result).toBeNull()
  })

  it("returns the first vault credential whose live ping succeeds", async () => {
    emitTestEvent("discover working vault provider")
    mockProviderCredentials.refreshProviderCredentialPool.mockResolvedValue(okPool({
      anthropic: {
        provider: "anthropic",
        revision: "vault_bad",
        updatedAt: "2026-04-13T00:00:00.000Z",
        credentials: { setupToken: "sk-bad" },
        config: {},
        provenance: { source: "auth-flow", updatedAt: "2026-04-13T00:00:00.000Z" },
      },
      minimax: {
        provider: "minimax",
        revision: "vault_good",
        updatedAt: "2026-04-13T00:00:00.000Z",
        credentials: { apiKey: "mm-good" },
        config: {},
        provenance: { source: "manual", updatedAt: "2026-04-13T00:00:00.000Z" },
      },
    }))
    const pingProvider = vi.fn<(provider: AgentProvider, config: Record<string, string>) => Promise<PingResult>>()
      .mockResolvedValueOnce({ ok: false, classification: "auth-failure", message: "bad" })
      .mockResolvedValueOnce({ ok: true })

    const result = await discoverWorkingProvider({
      agentName: "slugger",
      pingProvider,
    })

    expect(result).toEqual({
      provider: "minimax",
      credentials: { apiKey: "mm-good" },
      providerConfig: {},
    })
    expect(pingProvider).toHaveBeenCalledTimes(2)
    expect(pingProvider).toHaveBeenLastCalledWith("minimax", { apiKey: "mm-good" })
  })

  it("returns null when every vault credential fails ping", async () => {
    emitTestEvent("discover all vault credentials fail")
    mockProviderCredentials.refreshProviderCredentialPool.mockResolvedValue(okPool({
      minimax: {
        provider: "minimax",
        revision: "vault_bad",
        updatedAt: "2026-04-13T00:00:00.000Z",
        credentials: { apiKey: "mm-bad" },
        config: {},
        provenance: { source: "manual", updatedAt: "2026-04-13T00:00:00.000Z" },
      },
    }))
    const pingProvider = vi.fn<(provider: AgentProvider, config: Record<string, string>) => Promise<PingResult>>()
      .mockResolvedValue({ ok: false, classification: "auth-failure", message: "bad" })

    const result = await discoverWorkingProvider({
      agentName: "slugger",
      pingProvider,
    })

    expect(result).toBeNull()
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.provider_discovery_all_failed",
      meta: expect.objectContaining({ agentName: "slugger", candidateCount: 1 }),
    }))
  })
})

describe("discoverInstalledAgentCredentials", () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  it("returns credentials from unlockable installed agent vaults with source provenance", async () => {
    emitTestEvent("discover installed agent credentials")
    mockProviderCredentials.refreshProviderCredentialPool
      .mockResolvedValueOnce(okPool({
        minimax: {
          provider: "minimax",
          revision: "vault_mm",
          updatedAt: "2026-04-13T00:00:00.000Z",
          credentials: { apiKey: "mm-good" },
          config: {},
          provenance: { source: "auth-flow", updatedAt: "2026-04-13T00:00:00.000Z" },
        },
        azure: {
          provider: "azure",
          revision: "vault_az",
          updatedAt: "2026-04-13T00:00:00.000Z",
          credentials: { apiKey: "az-good" },
          config: { endpoint: "https://example.openai.azure.com", deployment: "gpt-5-4" },
          provenance: { source: "manual", updatedAt: "2026-04-13T00:00:00.000Z" },
        },
      }))
      .mockResolvedValueOnce({
        ok: false,
        reason: "unavailable",
        poolPath: "vault:locked:providers/*",
        error: "vault locked",
      })

    const result = await discoverInstalledAgentCredentials(["SerpentGuide", "slugger", "locked"])

    expect(result).toEqual([
      {
        agentName: "slugger",
        provider: "minimax",
        credentials: { apiKey: "mm-good" },
        providerConfig: {},
      },
      {
        agentName: "slugger",
        provider: "azure",
        credentials: { apiKey: "az-good" },
        providerConfig: { endpoint: "https://example.openai.azure.com", deployment: "gpt-5-4" },
      },
    ])
    expect(mockProviderCredentials.refreshProviderCredentialPool).toHaveBeenNthCalledWith(1, "slugger", { preserveCachedOnFailure: true })
    expect(mockProviderCredentials.refreshProviderCredentialPool).toHaveBeenNthCalledWith(2, "locked", { preserveCachedOnFailure: true })
  })

  it("returns an empty list when there are no reusable installed agent credentials", async () => {
    emitTestEvent("discover no installed credentials")
    mockProviderCredentials.refreshProviderCredentialPool.mockResolvedValue(okPool({}))

    await expect(discoverInstalledAgentCredentials(["SerpentGuide", "slugger"])).resolves.toEqual([])
  })

  it("ignores sparse provider entries while reading installed agent vaults", async () => {
    emitTestEvent("discover sparse installed credentials")
    mockProviderCredentials.refreshProviderCredentialPool.mockResolvedValue(okPool({
      minimax: undefined,
    }))

    await expect(discoverInstalledAgentCredentials(["slugger"])).resolves.toEqual([])
  })
})

describe("guideCanOfferOnV2", () => {
  it.each<[string, AgentProvider, Record<string, string>, Record<string, string>, boolean]>([
    ["an Anthropic key", "anthropic", { apiKey: "sk-made-up" }, {}, true],
    ["an Anthropic key for a proxy", "anthropic", { apiKey: "sk-made-up" }, { baseUrl: "https://proxy.example.test" }, false],
    ["a Claude sign-in token", "anthropic", { apiKey: "sk-ant-oat-made-up" }, {}, false],
    ["an Anthropic record without an API key", "anthropic", { setupToken: "made-up" }, {}, false],
    ["a MiniMax key", "minimax", { apiKey: "made-up" }, {}, true],
    ["an OpenAI API key", "openai-codex", { apiKey: "sk-made-up" }, {}, true],
    ["a Copilot token with its own address", "github-copilot", { githubToken: "made-up" }, { baseUrl: "https://copilot.example.test" }, true],
    ["a provider ouro-v2 can't use here", "azure", { apiKey: "made-up" }, {}, false],
  ])("%s", (_name, provider, credentials, providerConfig, offered) => {
    emitTestEvent("guide offers on ouro-v2")
    expect(guideCanOfferOnV2({ agentName: "slugger", provider, credentials, providerConfig })).toBe(offered)
  })
})

describe("describeDiscoveredCredentialSource", () => {
  it("labels installed-agent and env credential sources without exposing secrets", () => {
    emitTestEvent("describe discovered credential sources")

    expect(describeDiscoveredCredentialSource({
      agentName: "slugger",
      provider: "minimax",
      credentials: { apiKey: "mm-secret" },
      providerConfig: {},
    })).toBe("from slugger's vault")
    expect(describeDiscoveredCredentialSource({
      agentName: "env",
      provider: "anthropic",
      credentials: { setupToken: "sk-secret" },
      providerConfig: {},
    }, "ANTHROPIC_API_KEY")).toBe("from env: $ANTHROPIC_API_KEY")
    expect(describeDiscoveredCredentialSource({
      agentName: "env",
      provider: "anthropic",
      credentials: { setupToken: "sk-secret" },
      providerConfig: {},
    })).toBe("from env")
  })
})
