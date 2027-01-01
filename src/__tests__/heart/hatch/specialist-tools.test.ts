import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, it, expect, vi } from "vitest"

const mockPlayHatchAnimation = vi.fn(async (
  hatchlingName: string,
  writer?: (text: string) => void,
) => {
  writer?.(`\nmock hatch ${hatchlingName}\n`)
})

const mockCreateVaultAccount = vi.hoisted(() => vi.fn(async (
  _agentName: string,
  serverUrl: string,
  email: string,
) => ({ success: true, email, serverUrl })))

const mockStoreVaultUnlockSecret = vi.hoisted(() => vi.fn())
const mockResolveVaultUnlockStore = vi.hoisted(() => vi.fn())

const mockStoreProviderCredentials = vi.hoisted(() =>
  vi.fn(async (agentName: string, provider: string) => ({
    credentialPath: `vault:${agentName}:providers/${provider}`,
  })),
)

vi.mock("../../../heart/hatch/hatch-animation", () => ({
  playHatchAnimation: mockPlayHatchAnimation,
}))

vi.mock("../../../repertoire/vault-setup", () => ({
  createVaultAccount: mockCreateVaultAccount,
}))

vi.mock("../../../repertoire/vault-unlock", async () => {
  const actual = await vi.importActual<typeof import("../../../repertoire/vault-unlock")>("../../../repertoire/vault-unlock")
  return {
    promptConfirmedVaultUnlockSecret: actual.promptConfirmedVaultUnlockSecret,
    vaultUnlockSecretName: actual.vaultUnlockSecretName,
    storeVaultUnlockSecret: mockStoreVaultUnlockSecret,
    resolveVaultUnlockStore: mockResolveVaultUnlockStore,
  }
})

vi.mock("../../../heart/auth/auth-flow", () => ({
  storeProviderCredentials: mockStoreProviderCredentials,
}))

function makeTempDir(prefix: string): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), `${prefix}-`))
}

function resetCredentialMocks(): void {
  mockPlayHatchAnimation.mockClear()
  mockCreateVaultAccount.mockReset()
  mockCreateVaultAccount.mockImplementation(async (
    _agentName: string,
    serverUrl: string,
    email: string,
  ) => ({ success: true, email, serverUrl }))
  mockStoreVaultUnlockSecret.mockReset()
  mockResolveVaultUnlockStore.mockReset()
  mockStoreProviderCredentials.mockReset()
  mockStoreProviderCredentials.mockImplementation(async (agentName: string, provider: string) => ({
    credentialPath: `vault:${agentName}:providers/${provider}`,
  }))
}

describe("getSpecialistTools", () => {
  it("returns exactly 5 tool schemas", async () => {
    const { getSpecialistTools } = await import("../../../heart/hatch/specialist-tools")
    const tools = getSpecialistTools()
    expect(tools).toHaveLength(5)
  })

  it("includes complete_adoption with name, handoff_message, and optional contact params", async () => {
    const { getSpecialistTools } = await import("../../../heart/hatch/specialist-tools")
    const tools = getSpecialistTools()
    const adoptTool = tools.find((t) => t.function.name === "complete_adoption")
    expect(adoptTool).toBeDefined()
    const params = adoptTool!.function.parameters as any
    expect(params.required).toEqual(["name", "handoff_message"])
    expect(params.properties.name).toBeDefined()
    expect(params.properties.handoff_message).toBeDefined()
    expect(params.properties.phone).toBeDefined()
    expect(params.properties.teams_handle).toBeDefined()
  })

  it("includes settle tool", async () => {
    const { getSpecialistTools } = await import("../../../heart/hatch/specialist-tools")
    const tools = getSpecialistTools()
    const faTool = tools.find((t) => t.function.name === "settle")
    expect(faTool).toBeDefined()
  })

  it("includes read_file, write_file, and list_directory tools", async () => {
    const { getSpecialistTools } = await import("../../../heart/hatch/specialist-tools")
    const tools = getSpecialistTools()
    const names = tools.map((t) => t.function.name).sort()
    expect(names).toEqual(["complete_adoption", "list_directory", "read_file", "settle", "write_file"])
  })
})

describe("createSpecialistExecTool", () => {
  const cleanup: string[] = []

  afterEach(() => {
    resetCredentialMocks()
    while (cleanup.length > 0) {
      const entry = cleanup.pop()
      if (!entry) continue
      fs.rmSync(entry, { recursive: true, force: true })
    }
  })

  it("read_file returns file content", async () => {
    const tmpDir = makeTempDir("spec-tools-rf")
    cleanup.push(tmpDir)
    const filePath = path.join(tmpDir, "test.txt")
    fs.writeFileSync(filePath, "hello world", "utf-8")

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot: tmpDir,
      animationWriter: () => {},
    })

    const result = await execTool("read_file", { path: filePath })
    expect(result).toBe("hello world")
  })

  it("read_file returns error for missing file", async () => {
    const tmpDir = makeTempDir("spec-tools-rf-err")
    cleanup.push(tmpDir)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot: tmpDir,
      animationWriter: () => {},
    })

    const result = await execTool("read_file", { path: "/nonexistent/path.txt" })
    expect(result).toContain("error:")
  })

  it("write_file writes content to file", async () => {
    const tmpDir = makeTempDir("spec-tools-wf")
    cleanup.push(tmpDir)
    const filePath = path.join(tmpDir, "output.txt")

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot: tmpDir,
      animationWriter: () => {},
    })

    const result = await execTool("write_file", { path: filePath, content: "test content" })
    expect(result).toContain("wrote")
    expect(fs.readFileSync(filePath, "utf-8")).toBe("test content")
  })

  it("write_file coerces non-string content to JSON", async () => {
    const tmpDir = makeTempDir("spec-tools-wf-obj")
    cleanup.push(tmpDir)
    const filePath = path.join(tmpDir, "agent.json")

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot: tmpDir,
      animationWriter: () => {},
    })

    // Simulate model sending content as an object (parsed from JSON args)
    const result = await execTool("write_file", {
      path: filePath,
      content: { name: "TestAgent", provider: "anthropic" } as unknown as string,
    })
    expect(result).toContain("wrote")
    const written = fs.readFileSync(filePath, "utf-8")
    expect(JSON.parse(written)).toEqual({ name: "TestAgent", provider: "anthropic" })
  })

  it("write_file creates parent directories", async () => {
    const tmpDir = makeTempDir("spec-tools-wf-nested")
    cleanup.push(tmpDir)
    const filePath = path.join(tmpDir, "a", "b", "c.txt")

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot: tmpDir,
      animationWriter: () => {},
    })

    const result = await execTool("write_file", { path: filePath, content: "nested" })
    expect(result).toContain("wrote")
    expect(fs.readFileSync(filePath, "utf-8")).toBe("nested")
  })

  it("list_directory returns listing", async () => {
    const tmpDir = makeTempDir("spec-tools-ld")
    cleanup.push(tmpDir)
    fs.writeFileSync(path.join(tmpDir, "file1.txt"), "a", "utf-8")
    fs.mkdirSync(path.join(tmpDir, "subdir"))

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot: tmpDir,
      animationWriter: () => {},
    })

    const result = await execTool("list_directory", { path: tmpDir })
    expect(result).toContain("file1.txt")
    expect(result).toContain("subdir")
  })

  it("list_directory returns error for missing directory", async () => {
    const tmpDir = makeTempDir("spec-tools-ld-err")
    cleanup.push(tmpDir)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot: tmpDir,
      animationWriter: () => {},
    })

    const result = await execTool("list_directory", { path: "/nonexistent/dir" })
    expect(result).toContain("error:")
  })

  it("write_file returns error on failure", async () => {
    const tmpDir = makeTempDir("spec-tools-wf-err")
    cleanup.push(tmpDir)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot: tmpDir,
      animationWriter: () => {},
    })

    // /dev/null is a file, not a dir, so mkdirSync for a child path will fail
    const result = await execTool("write_file", { path: "/dev/null/impossible.txt", content: "fail" })
    expect(result).toContain("error:")
  })

  it("unknown tool returns error", async () => {
    const tmpDir = makeTempDir("spec-tools-unk")
    cleanup.push(tmpDir)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot: tmpDir,
      animationWriter: () => {},
    })

    const result = await execTool("unknown_tool", {})
    expect(result).toContain("error")
    expect(result).toContain("unknown")
  })
})

describe("complete_adoption via createSpecialistExecTool", () => {
  const cleanup: string[] = []

  afterEach(() => {
    resetCredentialMocks()
    while (cleanup.length > 0) {
      const entry = cleanup.pop()
      if (!entry) continue
      fs.rmSync(entry, { recursive: true, force: true })
    }
  })

  function setupTempDir(): string {
    const tmpDir = makeTempDir("spec-tools-adopt")
    cleanup.push(tmpDir)
    // Create psyche dir and 5 psyche files
    const psycheDir = path.join(tmpDir, "psyche")
    fs.mkdirSync(psycheDir, { recursive: true })
    fs.writeFileSync(path.join(psycheDir, "SOUL.md"), "# SOUL\nI am me.", "utf-8")
    fs.writeFileSync(path.join(psycheDir, "IDENTITY.md"), "# IDENTITY\nI am TestAgent.", "utf-8")
    fs.writeFileSync(path.join(psycheDir, "LORE.md"), "# LORE\nMy backstory.", "utf-8")
    fs.writeFileSync(path.join(psycheDir, "TACIT.md"), "# TACIT\nMy tacit knowledge.", "utf-8")
    fs.writeFileSync(path.join(psycheDir, "ASPIRATIONS.md"), "# ASPIRATIONS\nMy goals.", "utf-8")
    // Create agent.json
    fs.writeFileSync(path.join(tmpDir, "agent.json"), JSON.stringify({
      name: "TestAgent",
      provider: "anthropic",
      enabled: true,
    }, null, 2), "utf-8")
    return tmpDir
  }

  it("succeeds with valid bundle: scaffolds, moves, writes vault credentials, plays animation", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-adopt-bundles")
    cleanup.push(bundlesRoot)

    const animChunks: string[] = []
    const promptSecret = vi.fn(async () => "Human-chosen-hatch-secret1!")
    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: (text: string) => animChunks.push(text),
      promptSecret,
    })

    const result = await execTool("complete_adoption", {
      name: "TestAgent",
      handoff_message: "Welcome to the world!",
    })

    expect(result).toContain("success")
    expect(result).toContain("TestAgent")

    // Bundle should be moved to final location
    const finalBundle = path.join(bundlesRoot, "TestAgent.ouro")
    expect(fs.existsSync(finalBundle)).toBe(true)
    const agentConfig = JSON.parse(fs.readFileSync(path.join(finalBundle, "agent.json"), "utf-8")) as Record<string, unknown>
    expect(agentConfig.enabled).toBe(true)
    expect(agentConfig.vault).toEqual({
      email: "testagent@ouro.bot",
      serverUrl: "https://vault.ouro.bot",
    })

    // Scaffold dirs should exist
    expect(fs.existsSync(path.join(finalBundle, "desk", "_record", "notes"))).toBe(true)
    expect(fs.existsSync(path.join(finalBundle, "friends"))).toBe(true)
    expect(fs.existsSync(path.join(finalBundle, "tasks"))).toBe(true)
    expect(fs.existsSync(path.join(finalBundle, "skills"))).toBe(true)
    expect(fs.existsSync(path.join(finalBundle, "senses"))).toBe(true)

    // habits/ at bundle root (not tasks/habits/)
    expect(fs.existsSync(path.join(finalBundle, "habits"))).toBe(true)
    expect(fs.existsSync(path.join(finalBundle, "habits", "README.md"))).toBe(true)
    expect(fs.existsSync(path.join(finalBundle, "tasks", "habits"))).toBe(false)

    // Psyche files should be present
    expect(fs.existsSync(path.join(finalBundle, "psyche", "SOUL.md"))).toBe(true)

    // bundle-meta.json should exist
    expect(fs.existsSync(path.join(finalBundle, "bundle-meta.json"))).toBe(true)

    // Provider credentials should be written to the hatchling vault, not a legacy secrets file.
    expect(mockCreateVaultAccount).toHaveBeenCalledWith(
      "TestAgent",
      expect.any(String),
      expect.any(String),
      "Human-chosen-hatch-secret1!",
    )
    expect(mockStoreVaultUnlockSecret).toHaveBeenCalledWith(
      expect.objectContaining({ agentName: "TestAgent" }),
      "Human-chosen-hatch-secret1!",
    )
    expect(promptSecret).toHaveBeenCalledWith("Choose TestAgent's Ouro vault unlock secret (testagent@ouro.bot): ")
    expect(promptSecret).toHaveBeenCalledWith("Confirm TestAgent's Ouro vault unlock secret (testagent@ouro.bot): ")
    expect(promptSecret).toHaveBeenCalledTimes(2)
    expect(mockStoreProviderCredentials).toHaveBeenCalledWith(
      "TestAgent",
      "anthropic",
      { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
    )
    const legacyBundleSecretsFile = path.join(finalBundle, "secrets", "secrets.json")
    expect(fs.existsSync(legacyBundleSecretsFile)).toBe(false)

    // Animation should have played
    expect(animChunks.join("")).toContain("TestAgent")
    expect(animChunks.join("")).not.toContain("Human-chosen-hatch-secret1!")
    expect(result).not.toContain("Human-chosen-hatch-secret1!")
  }, 20000)

  it("makes the bundle ouro-v2's when that is where the agent will run", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-adopt-v2")
    cleanup.push(bundlesRoot)
    const lane = { provider: "minimax", model: "m" }
    fs.writeFileSync(path.join(tmpDir, "agent.json"), JSON.stringify({ version: 2, provider: "minimax", humanFacing: lane, agentFacing: lane, enabled: false }), "utf-8")
    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { apiKey: "k" },
      provider: "minimax",
      bundlesRoot,
      animationWriter: () => {},
      promptSecret: async () => "Human-chosen-hatch-secret1!",
      engine: "v2",
    })
    expect(await execTool("complete_adoption", { name: "TestAgent", handoff_message: "Hi" })).toContain("success")

    const bundle = path.join(bundlesRoot, "TestAgent.ouro")
    const agent = JSON.parse(fs.readFileSync(path.join(bundle, "agent.json"), "utf-8")) as Record<string, unknown>
    expect(agent).toMatchObject({ enabled: true, outward: lane, inner: lane })
    expect(agent).not.toHaveProperty("humanFacing")
    const meta = JSON.parse(fs.readFileSync(path.join(bundle, "bundle-meta.json"), "utf-8"))
    expect(meta).toMatchObject({ engine: "rust-v2" })
    expect(meta).not.toHaveProperty("runtimeVersion")
  }, 20000)

  it("refuses adoption before moving the bundle when no hidden vault secret prompt is available", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-adopt-no-secret-prompt")
    cleanup.push(tmpDir, bundlesRoot)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
    })

    const result = await execTool("complete_adoption", {
      name: "TestAgent",
      handoff_message: "Welcome to the world!",
    })

    expect(result).toContain("requires an interactive vault unlock secret prompt")
    expect(mockCreateVaultAccount).not.toHaveBeenCalled()
    expect(mockStoreVaultUnlockSecret).not.toHaveBeenCalled()
    expect(fs.existsSync(path.join(bundlesRoot, "TestAgent.ouro"))).toBe(false)
  }, 20000)

  it("refuses adoption before moving the bundle when the hidden vault secret prompt fails", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-adopt-secret-prompt-fails")
    cleanup.push(tmpDir, bundlesRoot)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
      promptSecret: async () => {
        throw new Error("terminal is not interactive")
      },
    })

    const result = await execTool("complete_adoption", {
      name: "TestAgent",
      handoff_message: "Welcome to the world!",
    })

    expect(result).toContain("error: failed to read hatchling vault unlock secret: terminal is not interactive")
    expect(mockCreateVaultAccount).not.toHaveBeenCalled()
    expect(mockStoreVaultUnlockSecret).not.toHaveBeenCalled()
    expect(fs.existsSync(path.join(bundlesRoot, "TestAgent.ouro"))).toBe(false)
  }, 20000)

  it("refuses adoption before moving the bundle when the hidden vault secret prompt is empty", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-adopt-empty-secret-prompt")
    cleanup.push(tmpDir, bundlesRoot)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
      promptSecret: async () => "   ",
    })

    const result = await execTool("complete_adoption", {
      name: "TestAgent",
      handoff_message: "Welcome to the world!",
    })

    expect(result).toContain("hatchling vault creation requires an unlock secret")
    expect(mockCreateVaultAccount).not.toHaveBeenCalled()
    expect(mockStoreVaultUnlockSecret).not.toHaveBeenCalled()
    expect(fs.existsSync(path.join(bundlesRoot, "TestAgent.ouro"))).toBe(false)
  }, 20000)

  it("returns error when psyche files are missing", async () => {
    const tmpDir = makeTempDir("spec-tools-adopt-missing")
    cleanup.push(tmpDir)
    // No psyche files
    fs.writeFileSync(path.join(tmpDir, "agent.json"), JSON.stringify({
      name: "TestAgent",
      provider: "anthropic",
    }, null, 2), "utf-8")

    const bundlesRoot = makeTempDir("spec-tools-adopt-bundles2")
    cleanup.push(bundlesRoot)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
      promptSecret: async () => "Human-chosen-hatch-secret1!",
    })

    const result = await execTool("complete_adoption", {
      name: "TestAgent",
      handoff_message: "Hello",
    })

    expect(result).toContain("error")
    expect(result).toContain("psyche")
  })

  it("returns error when name is not PascalCase", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-adopt-bundles3")
    cleanup.push(bundlesRoot)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
    })

    const result = await execTool("complete_adoption", {
      name: "not-pascal-case",
      handoff_message: "Hello",
    })

    expect(result).toContain("error")
    expect(result).toContain("PascalCase")
  })

  it("returns error when target bundle already exists", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-adopt-bundles4")
    cleanup.push(bundlesRoot)

    // Pre-create the target bundle
    fs.mkdirSync(path.join(bundlesRoot, "TestAgent.ouro"), { recursive: true })

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
    })

    const result = await execTool("complete_adoption", {
      name: "TestAgent",
      handoff_message: "Hello",
    })

    expect(result).toContain("error")
    expect(result).toContain("already exists")
  })

  it("returns error when agent.json is missing", async () => {
    const tmpDir = makeTempDir("spec-tools-adopt-noagent")
    cleanup.push(tmpDir)
    // Create psyche files but no agent.json
    const psycheDir = path.join(tmpDir, "psyche")
    fs.mkdirSync(psycheDir, { recursive: true })
    for (const f of ["SOUL.md", "IDENTITY.md", "LORE.md", "TACIT.md", "ASPIRATIONS.md"]) {
      fs.writeFileSync(path.join(psycheDir, f), `# ${f}\ncontent`, "utf-8")
    }

    const bundlesRoot = makeTempDir("spec-tools-adopt-bundles5")
    cleanup.push(bundlesRoot)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
    })

    const result = await execTool("complete_adoption", {
      name: "TestAgent",
      handoff_message: "Hello",
    })

    expect(result).toContain("error")
    expect(result).toContain("agent.json")
  })

  it("rolls back moved bundle when secrets write fails", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-adopt-bundles-rollback")
    cleanup.push(bundlesRoot)

    mockStoreProviderCredentials.mockImplementationOnce(async () => {
      const inFlightConfig = JSON.parse(
        fs.readFileSync(path.join(bundlesRoot, "TestAgent.ouro", "agent.json"), "utf-8"),
      ) as Record<string, unknown>
      expect(inFlightConfig.enabled).toBe(false)
      expect(inFlightConfig.vault).toEqual({
        email: "testagent@ouro.bot",
        serverUrl: "https://vault.ouro.bot",
      })
      throw new Error("mock secret write failed")
    })

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
      promptSecret: async () => "Human-chosen-hatch-secret1!",
    })

    const result = await execTool("complete_adoption", {
      name: "TestAgent",
      handoff_message: "Hello",
    })

    expect(result).toContain("error")
    // Bundle should be rolled back into the temp directory so the guide can retry
    const finalBundle = path.join(bundlesRoot, "TestAgent.ouro")
    expect(fs.existsSync(finalBundle)).toBe(false)
    expect(fs.existsSync(path.join(tmpDir, "agent.json"))).toBe(true)
    expect(fs.existsSync(path.join(tmpDir, "psyche", "SOUL.md"))).toBe(true)
  })

  it("refuses adoption before creating a vault account when this machine has no unlock store", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-adopt-no-store")
    cleanup.push(bundlesRoot)
    mockResolveVaultUnlockStore.mockImplementationOnce(() => {
      throw new Error("No supported secure local secret store was found on this machine for TestAgent.")
    })
    const promptSecret = vi.fn(async () => "Human-chosen-hatch-secret1!")

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
      promptSecret,
    })

    const result = await execTool("complete_adoption", { name: "TestAgent", handoff_message: "Hello" })

    expect(result).toContain("error: no local store for the vault unlock secret, so no vault was created.")
    expect(result).toContain("No supported secure local secret store")
    expect(mockResolveVaultUnlockStore).toHaveBeenCalledWith({
      agentName: "TestAgent",
      email: "testagent@ouro.bot",
      serverUrl: "https://vault.ouro.bot",
    })
    expect(promptSecret).not.toHaveBeenCalled()
    expect(mockCreateVaultAccount).not.toHaveBeenCalled()
    expect(fs.existsSync(path.join(bundlesRoot, "TestAgent.ouro"))).toBe(false)
    expect(fs.existsSync(tmpDir)).toBe(true)
  })

  it("rolls back moved bundle when hatchling vault creation fails", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-adopt-vault-failure")
    cleanup.push(bundlesRoot)
    mockCreateVaultAccount.mockResolvedValueOnce({ success: false, error: "account already exists" })

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
      promptSecret: async () => "Human-chosen-hatch-secret1!",
    })

    const result = await execTool("complete_adoption", {
      name: "TestAgent",
      handoff_message: "Hello",
    })

    expect(result).toContain("error: failed to write secrets")
    expect(result).toContain("failed to create vault: account already exists")
    expect(fs.existsSync(path.join(bundlesRoot, "TestAgent.ouro"))).toBe(false)
    expect(fs.existsSync(path.join(tmpDir, "agent.json"))).toBe(true)
  })

  it("can retry complete_adoption after a failed attempt", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-adopt-retry")
    cleanup.push(bundlesRoot)
    mockCreateVaultAccount.mockResolvedValueOnce({ success: false, error: "registration not allowed" })

    const { createSpecialistExecTool, parseAdoptionResult } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
      promptSecret: async () => "Human-chosen-hatch-secret1!",
    })

    const failed = await execTool("complete_adoption", { name: "TestAgent", handoff_message: "Hello" })
    expect(parseAdoptionResult(failed)).toEqual({
      ok: false,
      error: "failed to write secrets: failed to create vault: registration not allowed (code: vault-not-created)",
    })

    const retried = await execTool("complete_adoption", { name: "TestAgent", handoff_message: "Hello" })
    expect(parseAdoptionResult(retried)).toEqual({ ok: true, agentName: "TestAgent" })
    expect(fs.existsSync(path.join(bundlesRoot, "TestAgent.ouro", "agent.json"))).toBe(true)
  }, 20000)

  it("returns error when name parameter is missing", async () => {
    const tmpDir = makeTempDir("spec-tools-adopt-noname")
    cleanup.push(tmpDir)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: "test" },
      provider: "anthropic",
      bundlesRoot: tmpDir,
      animationWriter: () => {},
    })

    const result = await execTool("complete_adoption", {
      handoff_message: "Hello",
    })

    expect(result).toContain("error")
    expect(result).toContain("name")
  })

  it("creates initial friend record with phone externalId when provided", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-phone-bundles")
    cleanup.push(bundlesRoot)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
      humanName: "Ari",
      promptSecret: async () => "Human-chosen-hatch-secret1!",
    })

    const result = await execTool("complete_adoption", {
      name: "PhoneAgent",
      handoff_message: "Hello!",
      phone: "+1234567890",
    })

    expect(result).toContain("success")
    const finalBundle = path.join(bundlesRoot, "PhoneAgent.ouro")
    const friendsDir = path.join(finalBundle, "friends")
    const friendFiles = fs.readdirSync(friendsDir).filter((f) => f.endsWith(".json"))
    expect(friendFiles.length).toBe(1)
    const friend = JSON.parse(fs.readFileSync(path.join(friendsDir, friendFiles[0]), "utf-8"))
    expect(friend.externalIds).toEqual(expect.arrayContaining([
      expect.objectContaining({ provider: "imessage-handle", externalId: "+1234567890" }),
    ]))
    expect(friend.name).toBe("Ari")
  }, 20000)

  it("creates initial friend record with teams handle when provided", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-teams-bundles")
    cleanup.push(bundlesRoot)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
      humanName: "Ari",
      promptSecret: async () => "Human-chosen-hatch-secret1!",
    })

    const result = await execTool("complete_adoption", {
      name: "TeamsAgent",
      handoff_message: "Hello!",
      teams_handle: "ari@company.com",
    })

    expect(result).toContain("success")
    const finalBundle = path.join(bundlesRoot, "TeamsAgent.ouro")
    const friendsDir = path.join(finalBundle, "friends")
    const friendFiles = fs.readdirSync(friendsDir).filter((f) => f.endsWith(".json"))
    expect(friendFiles.length).toBe(1)
    const friend = JSON.parse(fs.readFileSync(path.join(friendsDir, friendFiles[0]), "utf-8"))
    expect(friend.externalIds).toEqual(expect.arrayContaining([
      expect.objectContaining({ provider: "aad", externalId: "ari@company.com" }),
    ]))
  }, 20000)

  it("uses 'primary' as friend name when humanName not provided", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-noname-bundles")
    cleanup.push(bundlesRoot)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
      // humanName intentionally omitted
      promptSecret: async () => "Human-chosen-hatch-secret1!",
    })

    const result = await execTool("complete_adoption", {
      name: "NoNameAgent",
      handoff_message: "Hello!",
      phone: "+1234567890",
    })

    expect(result).toContain("success")
    const finalBundle = path.join(bundlesRoot, "NoNameAgent.ouro")
    const friendsDir = path.join(finalBundle, "friends")
    const friendFiles = fs.readdirSync(friendsDir).filter((f) => f.endsWith(".json"))
    expect(friendFiles.length).toBe(1)
    const friend = JSON.parse(fs.readFileSync(path.join(friendsDir, friendFiles[0]), "utf-8"))
    expect(friend.name).toBe("primary")
  }, 20000)

  it("does not create friend record when no contact info provided", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-nocontact-bundles")
    cleanup.push(bundlesRoot)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      animationWriter: () => {},
      promptSecret: async () => "Human-chosen-hatch-secret1!",
    })

    const result = await execTool("complete_adoption", {
      name: "NoContactAgent",
      handoff_message: "Hello!",
    })

    expect(result).toContain("success")
    const finalBundle = path.join(bundlesRoot, "NoContactAgent.ouro")
    const friendsDir = path.join(finalBundle, "friends")
    // Only README.md should be there, no friend JSON files
    const friendFiles = fs.readdirSync(friendsDir).filter((f) => f.endsWith(".json"))
    expect(friendFiles.length).toBe(0)
  }, 20000)

  it("can complete adoption without an animation writer", async () => {
    const tmpDir = setupTempDir()
    const bundlesRoot = makeTempDir("spec-tools-no-writer-bundles")
    cleanup.push(bundlesRoot)

    const { createSpecialistExecTool } = await import("../../../heart/hatch/specialist-tools")
    const execTool = createSpecialistExecTool({
      tempDir: tmpDir,
      credentials: { setupToken: `sk-ant-oat01-${"a".repeat(80)}` },
      provider: "anthropic",
      bundlesRoot,
      promptSecret: async () => "Human-chosen-hatch-secret1!",
    })

    const result = await execTool("complete_adoption", {
      name: "NoWriterAgent",
      handoff_message: "Hello!",
    })

    expect(result).toContain("success")
    expect(fs.existsSync(path.join(bundlesRoot, "NoWriterAgent.ouro"))).toBe(true)
  }, 20000)
})

describe("parseAdoptionResult", () => {
  it("reads a successful adoption", async () => {
    const { parseAdoptionResult } = await import("../../../heart/hatch/specialist-tools")
    expect(parseAdoptionResult(JSON.stringify({ success: true, agentName: "Housesitter", bundlePath: "/x" })))
      .toEqual({ ok: true, agentName: "Housesitter" })
    expect(parseAdoptionResult({ success: true, agentName: "Housesitter" })).toEqual({ ok: true, agentName: "Housesitter" })
  })

  it("turns plain error text into a failed adoption instead of a JSON parse crash", async () => {
    const { parseAdoptionResult } = await import("../../../heart/hatch/specialist-tools")
    expect(parseAdoptionResult("error: failed to write secrets: No supported secure local secret store"))
      .toEqual({ ok: false, error: "failed to write secrets: No supported secure local secret store" })
    expect(parseAdoptionResult("   ")).toEqual({ ok: false, error: "complete_adoption returned nothing" })
  })

  it("treats JSON without success as a failure, keeping its error when present", async () => {
    const { parseAdoptionResult } = await import("../../../heart/hatch/specialist-tools")
    expect(parseAdoptionResult(JSON.stringify({ success: false, error: "vault down" }))).toEqual({ ok: false, error: "vault down" })
    expect(parseAdoptionResult(JSON.stringify({ success: true }))).toEqual({ ok: false, error: "complete_adoption did not report success" })
    expect(parseAdoptionResult("null")).toEqual({ ok: false, error: "complete_adoption did not report success" })
    expect(parseAdoptionResult(undefined)).toEqual({ ok: false, error: "complete_adoption did not report success" })
  })
})
