import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

describe("ensureSkillManagement", () => {
  let consoleLogSpy: ReturnType<typeof vi.spyOn> | null = null
  let consoleErrorSpy: ReturnType<typeof vi.spyOn> | null = null

  beforeEach(() => {
    vi.resetModules()
    consoleLogSpy = vi.spyOn(console, "log").mockImplementation(() => {})
    consoleErrorSpy = vi.spyOn(console, "error").mockImplementation(() => {})
  })

  afterEach(() => {
    consoleLogSpy?.mockRestore()
    consoleErrorSpy?.mockRestore()
    consoleLogSpy = null
    consoleErrorSpy = null
  })

  function mockFs(opts: { existsSync?: (p: string) => boolean; readdirSync?: () => string[]; readFileSync?: () => string }) {
    vi.doMock("fs", () => ({
      existsSync: opts.existsSync ?? (() => true),
      readdirSync: opts.readdirSync ?? (() => ["slugger.ouro"]),
      writeFileSync: vi.fn(),
      mkdirSync: vi.fn(),
      readFileSync: opts.readFileSync ?? (() => "# Skill"),
    }))
  }

  function mockIdentity() {
    vi.doMock("../../../heart/identity", () => ({
      getAgentBundlesRoot: () => "/mock/AgentBundles",
    }))
  }

  function mockNerves() {
    const emitNervesEvent = vi.fn()
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    return emitNervesEvent
  }

  it("skips when skill-management.md already exists in all bundles", async () => {
    mockFs({ existsSync: () => true, readdirSync: () => ["slugger.ouro"] })
    mockIdentity()
    mockNerves()

    const { ensureSkillManagement } = await import("../../../heart/daemon/skill-management-installer")
    await ensureSkillManagement()
    // No fetch, no write — early return
  })

  it("skips when bundles root does not exist", async () => {
    mockFs({ existsSync: () => false })
    mockIdentity()
    mockNerves()

    const { ensureSkillManagement } = await import("../../../heart/daemon/skill-management-installer")
    await ensureSkillManagement()
  })

  it("skips when no .ouro bundles found", async () => {
    mockFs({ existsSync: () => true, readdirSync: () => [] })
    mockIdentity()
    mockNerves()

    const { ensureSkillManagement } = await import("../../../heart/daemon/skill-management-installer")
    await ensureSkillManagement()
  })

  it("installs to a single bundle (singular agent message)", async () => {
    const existsSync = vi.fn((p: string) => {
      if (p === "/mock/AgentBundles") return true
      return !String(p).includes("skill-management")
    })
    vi.doMock("fs", () => ({
      existsSync,
      readdirSync: () => ["solo.ouro"],
      writeFileSync: vi.fn(),
      mkdirSync: vi.fn(),
      readFileSync: () => "# Content",
    }))
    mockIdentity()
    mockNerves()

    const { ensureSkillManagement } = await import("../../../heart/daemon/skill-management-installer")
    await ensureSkillManagement()

    vi.unstubAllGlobals()
  })

  it("writes the bundled skill, with no network, to all bundles missing the skill", async () => {
    const written: string[] = []
    const existsSync = vi.fn((p: string) => {
      if (p === "/mock/AgentBundles") return true
      return !String(p).includes("skill-management") // bundles exist, skill doesn't
    })
    vi.doMock("fs", () => ({
      existsSync,
      readdirSync: () => ["slugger.ouro", "other.ouro"],
      writeFileSync: vi.fn((p: string) => { written.push(p) }),
      readFileSync: () => "# Skill Content",
      mkdirSync: vi.fn(),
    }))
    mockIdentity()
    mockNerves()

    const fetchSpy = vi.fn()
    vi.stubGlobal("fetch", fetchSpy)

    const { ensureSkillManagement } = await import("../../../heart/daemon/skill-management-installer")
    await ensureSkillManagement()

    expect(fetchSpy).not.toHaveBeenCalled()
    expect(written).toContain("/mock/AgentBundles/slugger.ouro/skills/skill-management.md")
    expect(written).toContain("/mock/AgentBundles/other.ouro/skills/skill-management.md")

    vi.unstubAllGlobals()
  })

  it("warns and continues when the bundled asset cannot be read", async () => {
    mockFs({
      existsSync: (p: string) => p === "/mock/AgentBundles" ? true : !String(p).includes("skill-management"),
      readdirSync: () => ["slugger.ouro"],
      readFileSync: () => { throw new Error("asset unreadable") },
    })
    mockIdentity()
    const emitNervesEvent = mockNerves()

    const { ensureSkillManagement } = await import("../../../heart/daemon/skill-management-installer")
    await ensureSkillManagement()

    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({ level: "warn", event: "daemon.skill_management_install_error" }),
    )
    vi.unstubAllGlobals()
  })

  it("handles non-Error thrown values", async () => {
    mockFs({
      existsSync: (p: string) => p === "/mock/AgentBundles" ? true : !String(p).includes("skill-management"),
      readdirSync: () => ["slugger.ouro"],
      readFileSync: () => { throw "string error" },
    })
    mockIdentity()
    const emitNervesEvent = mockNerves()

    const { ensureSkillManagement } = await import("../../../heart/daemon/skill-management-installer")
    await ensureSkillManagement()

    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({ meta: expect.objectContaining({ error: "string error" }) }),
    )
    vi.unstubAllGlobals()
  })
})
