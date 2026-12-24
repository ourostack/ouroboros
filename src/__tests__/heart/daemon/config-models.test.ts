import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, expect, it, vi } from "vitest"
import { emitNervesEvent } from "../../../nerves/runtime"

const mockProviderCredentialRecords = vi.hoisted(() => new Map<string, {
  credentials: Record<string, string>
  config: Record<string, string>
}>())
vi.mock("../../../heart/provider-credentials", async () => {
  const actual = await vi.importActual<typeof import("../../../heart/provider-credentials")>("../../../heart/provider-credentials")
  const readPool = (agentName: string) => {
    const providers: Record<string, unknown> = {}
    for (const [key, record] of mockProviderCredentialRecords.entries()) {
      const [recordAgent, provider] = key.split(":")
      if (recordAgent !== agentName || !provider) continue
      providers[provider] = {
        provider,
        revision: `test_${provider}`,
        updatedAt: "2026-04-13T00:00:00.000Z",
        credentials: record.credentials,
        config: record.config,
        provenance: { source: "manual", updatedAt: "2026-04-13T00:00:00.000Z" },
      }
    }
    return {
      ok: true,
      poolPath: `vault:${agentName}:providers/*`,
      pool: {
        schemaVersion: 1,
        updatedAt: "2026-04-13T00:00:00.000Z",
        providers,
      },
    }
  }
  return {
    ...actual,
    refreshProviderCredentialPool: vi.fn(async (agentName: string, options?: { onProgress?: (message: string) => void }) => {
      options?.onProgress?.("reading vault items...")
      return readPool(agentName)
    }),
    readProviderCredentialRecord: vi.fn(async (agentName: string, provider: string) => {
      const record = mockProviderCredentialRecords.get(`${agentName}:${provider}`)
      if (!record) {
        return {
          ok: false,
          reason: "missing",
          poolPath: `vault:${agentName}:providers/*`,
          error: `${provider} credentials are missing`,
        }
      }
      return {
        ok: true,
        poolPath: `vault:${agentName}:providers/*`,
        record: {
          provider,
          revision: `test_${provider}`,
          updatedAt: "2026-04-13T00:00:00.000Z",
          credentials: record.credentials,
          config: record.config,
          provenance: { source: "manual", updatedAt: "2026-04-13T00:00:00.000Z" },
        },
      }
    }),
  }
})
import {
  listGithubCopilotModels,
  runOuroCli,
  type OuroCliDeps,
} from "../../../heart/daemon/daemon-cli"
import * as identity from "../../../heart/identity"

function emitTestEvent(testName: string): void {
  emitNervesEvent({
    component: "daemon",
    event: "daemon.test_run",
    message: testName,
    meta: { test: true },
  })
}

const cleanup: string[] = []

function makeTempDir(prefix: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `${prefix}-`))
  cleanup.push(dir)
  return dir
}

function writeAgentConfig(
  bundlesRoot: string,
  agentName: string,
  provider: string,
  model = "",
): void {
  const agentRoot = path.join(bundlesRoot, `${agentName}.ouro`)
  fs.mkdirSync(agentRoot, { recursive: true })
  const config = {
    version: 2,
    enabled: true,
    provider,
    humanFacing: { provider, model },
    agentFacing: { provider, model },
    phrases: { thinking: ["working"], tool: ["running tool"], followup: ["processing"] },
    context: { maxTokens: 80000, contextMargin: 20 },
  }
  fs.writeFileSync(path.join(agentRoot, "agent.json"), `${JSON.stringify(config, null, 2)}\n`, "utf8")
}

function seedCredentials(_homeDir: string, agentName: string, secrets: Record<string, unknown>): void {
  const providers = (secrets.providers && typeof secrets.providers === "object")
    ? secrets.providers as Record<string, Record<string, string>>
    : {}
  const copilot = providers["github-copilot"]
  if (copilot) {
    mockProviderCredentialRecords.set(`${agentName}:github-copilot`, {
      credentials: { githubToken: copilot.githubToken },
      config: { baseUrl: copilot.baseUrl },
    })
  }
}

function makeMockFetch(body: unknown, status = 200): typeof fetch {
  return (async () => ({
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
  })) as unknown as typeof fetch
}

function makeCliDeps(overrides: Partial<OuroCliDeps> = {}): OuroCliDeps {
  const output: string[] = []
  return {
    socketPath: "/tmp/test-socket",
    sendCommand: async () => ({ ok: true, summary: "" }),
    startDaemonProcess: async () => ({ pid: null }),
    writeStdout: (text: string) => output.push(text),
    checkSocketAlive: async () => false,
    cleanupStaleSocket: () => {},
    fallbackPendingMessage: () => "",
    ...overrides,
    _output: output,
  } as OuroCliDeps & { _output: string[] }
}

afterEach(() => {
  mockProviderCredentialRecords.clear()
  while (cleanup.length > 0) {
    const entry = cleanup.pop()
    if (!entry) continue
    fs.rmSync(entry, { recursive: true, force: true })
  }
})

describe("listGithubCopilotModels", () => {
  it("parses array response", async () => {
    emitTestEvent("listGithubCopilotModels array response")
    const body = [
      { id: "gpt-4o", name: "GPT-4o", capabilities: ["chat"] },
      { id: "claude-sonnet-4.6", name: "Claude Sonnet 4.6" },
    ]
    const mockFetch = vi.fn(makeMockFetch(body))
    const models = await listGithubCopilotModels("https://api.example.com", "tok", mockFetch as unknown as typeof fetch)
    expect(mockFetch.mock.calls[0][1]).toMatchObject({ headers: { "Copilot-Integration-Id": "copilot-developer-cli" } })
    expect(models).toHaveLength(2)
    expect(models[0].id).toBe("gpt-4o")
    expect(models[0].capabilities).toEqual(["chat"])
    expect(models[1].id).toBe("claude-sonnet-4.6")
    expect(models[1].capabilities).toBeUndefined()
  })

  it("parses { data: [...] } response", async () => {
    emitTestEvent("listGithubCopilotModels data wrapper")
    const body = { data: [{ id: "model-a", name: "Model A" }] }
    const models = await listGithubCopilotModels("https://api.example.com", "tok", makeMockFetch(body))
    expect(models).toHaveLength(1)
    expect(models[0].id).toBe("model-a")
  })

  it("throws on non-ok response", async () => {
    emitTestEvent("listGithubCopilotModels error response")
    await expect(
      listGithubCopilotModels("https://api.example.com", "tok", makeMockFetch({}, 403)),
    ).rejects.toThrow("HTTP 403")
  })

  it("strips trailing slashes from baseUrl", async () => {
    emitTestEvent("listGithubCopilotModels trailing slash")
    let requestedUrl = ""
    const mockFetch = (async (url: string) => {
      requestedUrl = url
      return { ok: true, status: 200, json: async () => [] }
    }) as unknown as typeof fetch
    await listGithubCopilotModels("https://api.example.com/", "tok", mockFetch)
    expect(requestedUrl).toBe("https://api.example.com/models")
  })
})

describe("ouro models for an agent on v1", () => {
  it("lists models for github-copilot provider", async () => {
    emitTestEvent("models github-copilot")
    const bundlesRoot = makeTempDir("config-models-ghc")
    const homeDir = makeTempDir("config-models-home")
    writeAgentConfig(bundlesRoot, "TestAgent", "github-copilot")
    seedCredentials(homeDir, "TestAgent", {
      providers: {
        "github-copilot": {
          model: "claude-sonnet-4.6",
          githubToken: "ghp_test",
          baseUrl: "https://api.copilot.example.com",
        },
      },
    })

    const bundlesSpy = vi.spyOn(identity, "getAgentBundlesRoot").mockReturnValue(bundlesRoot)

    const body = [
      { id: "gpt-4o", name: "GPT-4o", capabilities: ["chat", "embeddings"] },
      { id: "claude-sonnet-4.6", name: "Claude Sonnet 4.6" },
    ]
    const deps = makeCliDeps({ bundlesRoot, fetchImpl: makeMockFetch(body) })
    const result = await runOuroCli(["models", "--agent", "TestAgent"], deps)

    expect(result).toContain("available models:")
    expect(result).toContain("gpt-4o")
    expect(result).toContain("claude-sonnet-4.6")
    expect(result).toContain("chat, embeddings")

    let written = ""
    const write = (text: string): void => { written += text }
    await runOuroCli(["models", "--agent", "TestAgent", "--json"], makeCliDeps({ bundlesRoot, fetchImpl: makeMockFetch(body), writeStdout: write, writeRaw: write }))
    expect(JSON.parse(written)).toEqual({ ok: true, command: "models", data: {
      lanes: { outward: { provider: "github-copilot", model: "" }, inner: { provider: "github-copilot", model: "" } },
      newer: [],
      providers: [{ provider: "github-copilot", url: "https://api.copilot.example.com", models: body }],
      unavailable: [],
    } })
    expect(await runOuroCli(["models", "--agent", "TestAgent"], makeCliDeps({ bundlesRoot, fetchImpl: makeMockFetch([]) }))).toBe("no models found")

    vi.stubGlobal("fetch", makeMockFetch([body[1]]))
    expect(await runOuroCli(["models", "--agent", "TestAgent"], makeCliDeps({ bundlesRoot }))).toBe("available models:\n  claude-sonnet-4.6")
    vi.unstubAllGlobals()

    // Half a saved sign-in is no sign-in.
    mockProviderCredentialRecords.set("TestAgent:github-copilot", { credentials: { githubToken: "ghp_test" }, config: {} })
    await expect(runOuroCli(["models", "--agent", "TestAgent"], deps)).rejects.toThrow("ouro auth --agent TestAgent --provider github-copilot")

    bundlesSpy.mockRestore()
  })

  it("says when it can't list a provider's models, and how to pick one anyway", async () => {
    emitTestEvent("models non-ghc")
    const bundlesRoot = makeTempDir("config-models-azure")
    writeAgentConfig(bundlesRoot, "AzAgent", "azure")
    const bundlesSpy = vi.spyOn(identity, "getAgentBundlesRoot").mockReturnValue(bundlesRoot)

    await expect(runOuroCli(["models", "--agent", "AzAgent"], makeCliDeps())).rejects.toMatchObject({
      code: "models-unavailable",
      message: "ouro can't list azure's models for an agent on v1; azure's own documentation lists them. To move AzAgent to one, run: ouro use --agent AzAgent --lane <outward|inner> --provider azure --model <model>",
    })

    bundlesSpy.mockRestore()
  })

  it("throws when github-copilot credentials missing", async () => {
    emitTestEvent("models missing creds")
    const bundlesRoot = makeTempDir("config-models-nocreds")
    const homeDir = makeTempDir("config-models-nocreds-home")
    writeAgentConfig(bundlesRoot, "NoCreds", "github-copilot")

    const bundlesSpy = vi.spyOn(identity, "getAgentBundlesRoot").mockReturnValue(bundlesRoot)

    const deps = makeCliDeps()
    await expect(
      runOuroCli(["models", "--agent", "NoCreds"], deps),
    ).rejects.toThrow("github-copilot credentials not configured")

    bundlesSpy.mockRestore()
  })
})

