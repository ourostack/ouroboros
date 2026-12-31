import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest"

vi.mock("../../../nerves/runtime", () => ({
  emitNervesEvent: vi.fn(),
}))

describe("ouro-version-manager", () => {
  const tmpHomes: string[] = []

  beforeEach(() => {
    vi.clearAllMocks()
  })

  afterEach(() => {
    while (tmpHomes.length > 0) {
      const home = tmpHomes.pop()
      if (home) fs.rmSync(home, { recursive: true, force: true })
    }
  })

  function writeInstalledRuntime(version: string, files: Record<string, string>): string {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-version-manager-test-"))
    tmpHomes.push(home)
    const packageRoot = path.join(home, ".ouro-cli", "versions", version, "node_modules", "@ouro.bot", "cli")
    fs.mkdirSync(packageRoot, { recursive: true })

    for (const [relativePath, content] of Object.entries(files)) {
      const absolutePath = path.join(packageRoot, relativePath)
      fs.mkdirSync(path.dirname(absolutePath), { recursive: true })
      fs.writeFileSync(absolutePath, content, "utf8")
    }

    return home
  }

  describe("getOuroCliHome", () => {
    it("returns <homeDir>/.ouro-cli", async () => {
      const { getOuroCliHome } = await import("../../../heart/versioning/ouro-version-manager")
      const result = getOuroCliHome("/Users/test")
      expect(result).toBe("/Users/test/.ouro-cli")
    })
  })

  describe("getCurrentVersion", () => {
    it("resolves CurrentVersion symlink and extracts version directory name", async () => {
      const { getCurrentVersion } = await import("../../../heart/versioning/ouro-version-manager")
      const deps = {
        homeDir: "/Users/test",
        readlinkSync: vi.fn().mockReturnValue("/Users/test/.ouro-cli/versions/0.1.0-alpha.80"),
      }
      const result = getCurrentVersion(deps)
      expect(result).toBe("0.1.0-alpha.80")
      expect(deps.readlinkSync).toHaveBeenCalledWith("/Users/test/.ouro-cli/CurrentVersion")
    })

    it("returns null when symlink does not exist", async () => {
      const { getCurrentVersion } = await import("../../../heart/versioning/ouro-version-manager")
      const deps = {
        homeDir: "/Users/test",
        readlinkSync: vi.fn().mockImplementation(() => { throw new Error("ENOENT") }),
      }
      const result = getCurrentVersion(deps)
      expect(result).toBeNull()
    })
  })

  describe("getPreviousVersion", () => {
    it("resolves previous symlink and extracts version directory name", async () => {
      const { getPreviousVersion } = await import("../../../heart/versioning/ouro-version-manager")
      const deps = {
        homeDir: "/Users/test",
        readlinkSync: vi.fn().mockReturnValue("/Users/test/.ouro-cli/versions/0.1.0-alpha.79"),
      }
      const result = getPreviousVersion(deps)
      expect(result).toBe("0.1.0-alpha.79")
      expect(deps.readlinkSync).toHaveBeenCalledWith("/Users/test/.ouro-cli/previous")
    })

    it("returns null when symlink does not exist", async () => {
      const { getPreviousVersion } = await import("../../../heart/versioning/ouro-version-manager")
      const deps = {
        homeDir: "/Users/test",
        readlinkSync: vi.fn().mockImplementation(() => { throw new Error("ENOENT") }),
      }
      const result = getPreviousVersion(deps)
      expect(result).toBeNull()
    })
  })

  it("forgets a dangling previous link without changing one whose version is still installed", async () => {
    const { getMissingPrevious, getPreviousVersion } = await import("../../../heart/versioning/ouro-version-manager")
    const homeDir = writeInstalledRuntime("0.1.0-alpha.79", {})
    const cliHome = path.join(homeDir, ".ouro-cli")
    const versionDir = path.join(cliHome, "versions", "0.1.0-alpha.79")
    const previousPath = path.join(cliHome, "previous")
    expect(getMissingPrevious(homeDir)).toBeNull()
    fs.symlinkSync(versionDir, previousPath)
    expect(getMissingPrevious(homeDir)).toBeNull()
    expect(getPreviousVersion({ homeDir })).toBe("0.1.0-alpha.79")

    fs.rmSync(versionDir, { recursive: true })
    const missing = getMissingPrevious(homeDir)
    expect(missing?.version).toBe("0.1.0-alpha.79")
    missing!.forget()

    expect(fs.readdirSync(cliHome)).not.toContain("previous")
    expect(getPreviousVersion({ homeDir })).toBeNull()
    expect(getMissingPrevious(homeDir)).toBeNull()
  })

  describe("buildChangelogCommand", () => {
    it("returns ouro changelog command when current and previous versions differ", async () => {
      const { buildChangelogCommand } = await import("../../../heart/versioning/ouro-version-manager")
      expect(buildChangelogCommand("0.1.0-alpha.79", "0.1.0-alpha.80")).toBe("ouro changelog --from 0.1.0-alpha.79")
    })

    it("returns null when previous version is missing or unchanged", async () => {
      const { buildChangelogCommand } = await import("../../../heart/versioning/ouro-version-manager")
      expect(buildChangelogCommand(null, "0.1.0-alpha.80")).toBeNull()
      expect(buildChangelogCommand("0.1.0-alpha.80", "0.1.0-alpha.80")).toBeNull()
    })
  })

  describe("listInstalledVersions", () => {
    it("reads versions/ directory and returns entries", async () => {
      const { listInstalledVersions } = await import("../../../heart/versioning/ouro-version-manager")
      const deps = {
        homeDir: "/Users/test",
        readdirSync: vi.fn().mockReturnValue([
          { name: "0.1.0-alpha.79", isDirectory: () => true },
          { name: "0.1.0-alpha.80", isDirectory: () => true },
          { name: ".DS_Store", isDirectory: () => false },
        ]),
      }
      const result = listInstalledVersions(deps)
      expect(result).toEqual(["0.1.0-alpha.79", "0.1.0-alpha.80"])
      expect(deps.readdirSync).toHaveBeenCalledWith("/Users/test/.ouro-cli/versions", { withFileTypes: true })
    })

    it("returns empty array when versions directory does not exist", async () => {
      const { listInstalledVersions } = await import("../../../heart/versioning/ouro-version-manager")
      const deps = {
        homeDir: "/Users/test",
        readdirSync: vi.fn().mockImplementation(() => { throw new Error("ENOENT") }),
      }
      const result = listInstalledVersions(deps)
      expect(result).toEqual([])
    })
  })

  describe("validateInstalledVersionForActivation", () => {
    it("passes clean installed runtime package payloads", async () => {
      const { validateInstalledVersionForActivation } = await import("../../../heart/versioning/ouro-version-manager")
      const homeDir = writeInstalledRuntime("0.1.0-alpha.80", {
        "package.json": JSON.stringify({ name: "@ouro.bot/cli", version: "0.1.0-alpha.80" }),
        "dist/heart/daemon/ouro-entry.js": "console.log('clean runtime')",
      })

      const result = validateInstalledVersionForActivation("0.1.0-alpha.80", { homeDir })

      expect(result.ok).toBe(true)
      expect(result.violations).toEqual([])
    })

    it("blocks installed runtime package payloads containing removed user-facing failure text", async () => {
      const { validateInstalledVersionForActivation } = await import("../../../heart/versioning/ouro-version-manager")
      const removedNotice = [
        "live iMessage turn timed out",
        "I captured it for recovery instead of silently hanging",
      ].join("; ")
      const homeDir = writeInstalledRuntime("0.1.0-alpha.79", {
        "package.json": JSON.stringify({ name: "@ouro.bot/cli", version: "0.1.0-alpha.79" }),
        "dist/senses/bluebubbles/index.js": `throw new Error(${JSON.stringify(removedNotice)})`,
      })

      const result = validateInstalledVersionForActivation("0.1.0-alpha.79", { homeDir })

      expect(result.ok).toBe(false)
      expect(result.message).toContain("contains blocked package assets")
      expect(result.violations).toEqual([
        "dist/senses/bluebubbles/index.js contains removed BlueBubbles timeout notice",
      ])
    })

    it("blocks activation when the installed runtime package is missing", async () => {
      const { validateInstalledVersionForActivation } = await import("../../../heart/versioning/ouro-version-manager")
      const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-version-manager-test-"))
      tmpHomes.push(homeDir)

      const result = validateInstalledVersionForActivation("0.1.0-alpha.79", { homeDir })

      expect(result.ok).toBe(false)
      expect(result.message).toContain("missing its @ouro.bot/cli package")
    })

    it("blocks activation when a text payload file cannot be inspected", async () => {
      const { validateInstalledVersionForActivation } = await import("../../../heart/versioning/ouro-version-manager")
      const homeDir = writeInstalledRuntime("0.1.0-alpha.80", {
        "package.json": JSON.stringify({ name: "@ouro.bot/cli", version: "0.1.0-alpha.80" }),
        "dist/heart/daemon/ouro-entry.js": "clean runtime",
      })

      const result = validateInstalledVersionForActivation("0.1.0-alpha.80", {
        homeDir,
        readFileSync: vi.fn(() => { throw new Error("permission denied") }),
      })

      expect(result.ok).toBe(false)
      expect(result.violations).toEqual([
        "dist/heart/daemon/ouro-entry.js could not be inspected: permission denied",
        "package.json could not be inspected: permission denied",
      ])
    })

    it("ignores non-text package payload files and special directory entries", async () => {
      const { validateInstalledVersionForActivation } = await import("../../../heart/versioning/ouro-version-manager")
      const homeDir = writeInstalledRuntime("0.1.0-alpha.80", {
        "package.json": JSON.stringify({ name: "@ouro.bot/cli", version: "0.1.0-alpha.80" }),
        "assets/logo.png": "not text inspected by the activation guard",
      })
      const packageRoot = path.join(homeDir, ".ouro-cli", "versions", "0.1.0-alpha.80", "node_modules", "@ouro.bot", "cli")
      fs.symlinkSync("../package.json", path.join(packageRoot, "assets", "package-link"))
      const readFileSync = vi.fn((p: string, encoding: BufferEncoding) => {
        if (p.endsWith(".png")) throw new Error("png should not be read")
        return fs.readFileSync(p, encoding)
      })

      const result = validateInstalledVersionForActivation("0.1.0-alpha.80", { homeDir, readFileSync })

      expect(result.ok).toBe(true)
      expect(result.violations).toEqual([])
      expect(readFileSync.mock.calls.some(([p]) => String(p).endsWith(".png"))).toBe(false)
    })
  })

  describe("activateVersion", () => {
    const CURRENT = "/Users/test/.ouro-cli/CurrentVersion"
    const TEMP = `${CURRENT}.next-${process.pid}`

    it("updates previous to the old target, then swaps CurrentVersion atomically", async () => {
      const { activateVersion } = await import("../../../heart/versioning/ouro-version-manager")
      const unlinkCalls: string[] = []
      const symlinkCalls: Array<{ target: string; path: string }> = []
      const deps = {
        homeDir: "/Users/test",
        readlinkSync: vi.fn().mockImplementation((p: string) => {
          if (p === CURRENT) return "/Users/test/.ouro-cli/versions/0.1.0-alpha.79"
          throw new Error("ENOENT")
        }),
        unlinkSync: vi.fn().mockImplementation((p: string) => { unlinkCalls.push(p) }),
        symlinkSync: vi.fn().mockImplementation((target: string, p: string) => { symlinkCalls.push({ target, path: p }) }),
        renameSync: vi.fn(),
        existsSync: vi.fn().mockReturnValue(true),
      }
      activateVersion("0.1.0-alpha.80", deps)

      expect(unlinkCalls).toContain("/Users/test/.ouro-cli/previous")
      expect(unlinkCalls).not.toContain(CURRENT)
      expect(symlinkCalls).toEqual([
        { target: "/Users/test/.ouro-cli/versions/0.1.0-alpha.80", path: TEMP },
        { target: "/Users/test/.ouro-cli/versions/0.1.0-alpha.79", path: "/Users/test/.ouro-cli/previous" },
      ])
      expect(deps.renameSync).toHaveBeenCalledWith(TEMP, CURRENT)
    })

    it("falls back to unlink and link when rename cannot replace CurrentVersion", async () => {
      const { activateVersion } = await import("../../../heart/versioning/ouro-version-manager")
      const symlinkCalls: Array<{ target: string; path: string }> = []
      const deps = {
        homeDir: "/Users/test",
        readlinkSync: vi.fn().mockImplementation(() => { throw new Error("ENOENT") }),
        unlinkSync: vi.fn().mockImplementation(() => { throw new Error("ENOENT") }),
        symlinkSync: vi.fn().mockImplementation((target: string, p: string) => { symlinkCalls.push({ target, path: p }) }),
        renameSync: vi.fn().mockImplementation(() => { throw new Error("EISDIR") }),
        existsSync: vi.fn().mockReturnValue(false),
      }
      activateVersion("0.1.0-alpha.80", deps)
      expect(symlinkCalls).toContainEqual({ target: "/Users/test/.ouro-cli/versions/0.1.0-alpha.80", path: CURRENT })

      const unlinked: string[] = []
      const existing = {
        ...deps,
        unlinkSync: vi.fn().mockImplementation((p: string) => { unlinked.push(p) }),
        existsSync: vi.fn().mockReturnValue(true),
      }
      activateVersion("0.1.0-alpha.80", existing)
      expect(unlinked).toEqual([TEMP, TEMP, CURRENT])
    })
  })

  describe("ensureLayout", () => {
    it("creates ~/.ouro-cli/, ~/.ouro-cli/bin/, ~/.ouro-cli/versions/", async () => {
      const { ensureLayout } = await import("../../../heart/versioning/ouro-version-manager")
      const mkdirCalls: Array<{ path: string; options: unknown }> = []
      const deps = {
        homeDir: "/Users/test",
        mkdirSync: vi.fn().mockImplementation((p: string, opts: unknown) => { mkdirCalls.push({ path: p, options: opts }) }),
      }
      ensureLayout(deps)
      expect(mkdirCalls).toContainEqual({ path: "/Users/test/.ouro-cli", options: { recursive: true } })
      expect(mkdirCalls).toContainEqual({ path: "/Users/test/.ouro-cli/bin", options: { recursive: true } })
      expect(mkdirCalls).toContainEqual({ path: "/Users/test/.ouro-cli/versions", options: { recursive: true } })
    })
  })

  describe("bootstrapCliLayout (integration)", () => {
    it("creates layout and activates a version", async () => {
      const { ensureLayout, activateVersion } = await import("../../../heart/versioning/ouro-version-manager")
      const mkdirCalls: string[] = []
      const symlinkCalls: Array<{ target: string; path: string }> = []

      const sharedDeps = {
        homeDir: "/Users/test",
        mkdirSync: vi.fn().mockImplementation((p: string) => { mkdirCalls.push(p) }),
        readlinkSync: vi.fn().mockImplementation(() => { throw new Error("ENOENT") }),
        unlinkSync: vi.fn(),
        symlinkSync: vi.fn().mockImplementation((target: string, p: string) => { symlinkCalls.push({ target, path: p }) }),
        renameSync: vi.fn(),
        existsSync: vi.fn().mockReturnValue(false),
      }

      // 1. Create layout
      ensureLayout(sharedDeps)
      expect(mkdirCalls).toContain("/Users/test/.ouro-cli")
      expect(mkdirCalls).toContain("/Users/test/.ouro-cli/bin")
      expect(mkdirCalls).toContain("/Users/test/.ouro-cli/versions")

      // 2. Activate version
      activateVersion("0.1.0-alpha.80", sharedDeps)
      expect(symlinkCalls).toContainEqual({
        target: "/Users/test/.ouro-cli/versions/0.1.0-alpha.80",
        path: `/Users/test/.ouro-cli/CurrentVersion.next-${process.pid}`,
      })
      expect(sharedDeps.renameSync).toHaveBeenCalledWith(`/Users/test/.ouro-cli/CurrentVersion.next-${process.pid}`, "/Users/test/.ouro-cli/CurrentVersion")
    })
  })

  describe("cliVersionAtLeast", () => {
    it("accepts the same release or a newer one", async () => {
      const { cliVersionAtLeast } = await import("../../../heart/versioning/ouro-version-manager")
      expect(cliVersionAtLeast("0.1.0-alpha.1710", "0.1.0-alpha.1710")).toBe(true)
      expect(cliVersionAtLeast("0.1.0-alpha.1711", "0.1.0-alpha.1710")).toBe(true)
      expect(cliVersionAtLeast("0.1.0-alpha.1704", "0.1.0-alpha.1710")).toBe(false)
    })

    it("never takes a version it cannot order for a newer one", async () => {
      const { cliVersionAtLeast } = await import("../../../heart/versioning/ouro-version-manager")
      // A daemon that reports no version shows "unknown", which sorts after any number as text.
      expect(cliVersionAtLeast("unknown", "0.1.0-alpha.1710")).toBe(false)
      expect(cliVersionAtLeast("0.1.0-alpha.1711", "unknown")).toBe(false)
      expect(cliVersionAtLeast("v2", "v2")).toBe(true)
    })
  })

  describe("compareCliVersions", () => {
    it("orders alpha-suffixed versions numerically", async () => {
      const { compareCliVersions } = await import("../../../heart/versioning/ouro-version-manager")
      expect(compareCliVersions("0.1.0-alpha.10", "0.1.0-alpha.9")).toBeGreaterThan(0)
      expect(compareCliVersions("0.1.0-alpha.9", "0.1.0-alpha.10")).toBeLessThan(0)
      expect(compareCliVersions("0.1.0-alpha.10", "0.1.0-alpha.10")).toBe(0)
    })

    it("falls back to lex compare for non-alpha versions", async () => {
      const { compareCliVersions } = await import("../../../heart/versioning/ouro-version-manager")
      // Both fall through to lex compare
      expect(compareCliVersions("0.2.0", "0.1.0")).toBeGreaterThan(0)
      expect(compareCliVersions("0.1.0", "0.2.0")).toBeLessThan(0)
      expect(compareCliVersions("0.1.0", "0.1.0")).toBe(0)
    })

    it("handles mixed alpha + non-alpha consistently via lex fallback", async () => {
      const { compareCliVersions } = await import("../../../heart/versioning/ouro-version-manager")
      // One side has alpha, one doesn't — both fall through to lex compare
      // because the regex match condition requires both to have alpha tails.
      const result = compareCliVersions("0.1.0", "0.1.0-alpha.10")
      expect(result).not.toBe(0)
    })
  })

  describe("selectVersionsToPrune", () => {
    it("returns empty when installed count is at or below retain", async () => {
      const { selectVersionsToPrune } = await import("../../../heart/versioning/ouro-version-manager")
      expect(selectVersionsToPrune(["0.1.0-alpha.1", "0.1.0-alpha.2"], { current: null, previous: null }, 5)).toEqual([])
      expect(selectVersionsToPrune(["0.1.0-alpha.1", "0.1.0-alpha.2", "0.1.0-alpha.3", "0.1.0-alpha.4", "0.1.0-alpha.5"], { current: null, previous: null }, 5)).toEqual([])
    })

    it("keeps the N most recent and deletes the rest", async () => {
      const { selectVersionsToPrune } = await import("../../../heart/versioning/ouro-version-manager")
      const installed = [
        "0.1.0-alpha.85",
        "0.1.0-alpha.90",
        "0.1.0-alpha.100",
        "0.1.0-alpha.95",
        "0.1.0-alpha.110",
        "0.1.0-alpha.120",
        "0.1.0-alpha.115",
      ]
      const result = selectVersionsToPrune(installed, { current: null, previous: null }, 3)
      // Sorted descending: 120, 115, 110, 100, 95, 90, 85
      // Keep top 3: 120, 115, 110
      // Delete: 100, 95, 90, 85
      expect(new Set(result)).toEqual(new Set(["0.1.0-alpha.85", "0.1.0-alpha.90", "0.1.0-alpha.95", "0.1.0-alpha.100"]))
    })

    it("always preserves the currently-active version even if older than the retention window", async () => {
      const { selectVersionsToPrune } = await import("../../../heart/versioning/ouro-version-manager")
      const installed = ["0.1.0-alpha.1", "0.1.0-alpha.2", "0.1.0-alpha.3", "0.1.0-alpha.4", "0.1.0-alpha.5"]
      const result = selectVersionsToPrune(installed, { current: "0.1.0-alpha.1", previous: null }, 2)
      // alpha.1 is current; the one place left goes to the newest, alpha.5.
      expect(new Set(result)).toEqual(new Set(["0.1.0-alpha.2", "0.1.0-alpha.3", "0.1.0-alpha.4"]))
      expect(result).not.toContain("0.1.0-alpha.1")
    })

    it("always preserves the previous version so rollback stays available", async () => {
      const { selectVersionsToPrune } = await import("../../../heart/versioning/ouro-version-manager")
      const installed = ["0.1.0-alpha.1", "0.1.0-alpha.2", "0.1.0-alpha.3", "0.1.0-alpha.4", "0.1.0-alpha.5"]
      const result = selectVersionsToPrune(installed, { current: "0.1.0-alpha.5", previous: "0.1.0-alpha.1" }, 2)
      // alpha.5 = current. alpha.1 = previous. They fill both places.
      expect(new Set(result)).toEqual(new Set(["0.1.0-alpha.2", "0.1.0-alpha.3", "0.1.0-alpha.4"]))
      expect(result).not.toContain("0.1.0-alpha.1")
      expect(result).not.toContain("0.1.0-alpha.5")
    })
  })

  describe("selectVersionsToPrune while an update waits for its switch", () => {
    it("keeps no more versions than asked: a newer release replaces the waiting one, and the previous one goes last", async () => {
      const { selectVersionsToPrune } = await import("../../../heart/versioning/ouro-version-manager")
      const installed = ["0.1.0-alpha.2798", "0.1.0-alpha.2810", "0.1.0-alpha.2814", "0.1.0-alpha.2816"]
      const links = { current: "0.1.0-alpha.2810", previous: "0.1.0-alpha.2798" }
      const waiting = { ...links, waiting: "0.1.0-alpha.2816" }
      expect(selectVersionsToPrune(installed, waiting, 2)).toEqual(["0.1.0-alpha.2798", "0.1.0-alpha.2814"])
      expect(selectVersionsToPrune(installed, waiting, 3)).toEqual(["0.1.0-alpha.2814"])
      // Making room for an install keeps the way back.
      expect(selectVersionsToPrune(installed, links, 0)).toEqual(["0.1.0-alpha.2814", "0.1.0-alpha.2816"])
    })
  })

  describe("bytesFreedWithoutPrevious", () => {
    it("counts what goes with the previous version, and only files whose every link goes", async () => {
      const { bytesFreedWithoutPrevious, pruneOldVersions } = await import("../../../heart/versioning/ouro-version-manager")
      const home = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-frees-"))
      const cli = path.join(home, ".ouro-cli")
      const dir = (version: string) => path.join(cli, "versions", version)
      const mib = 1024 ** 2
      const fill = (file: string) => { fs.mkdirSync(path.dirname(file), { recursive: true }); fs.writeFileSync(file, Buffer.alloc(mib, 1)) }
      const stamp = (version: string, tree: string) => {
        const file = path.join(dir(version), "node_modules", "@ouro.bot", "cli", "vendor", "desk", ".ouro-desk.json")
        fs.mkdirSync(path.dirname(file), { recursive: true })
        fs.writeFileSync(file, JSON.stringify({ tree }))
      }
      const copy = (tree: string) => path.join(home, ".cache", "ouroboros", "desk", tree, "server.js")
      const [oldTree, newTree] = ["a".repeat(40), "b".repeat(40)]
      vi.stubEnv("NODE_COMPILE_CACHE", "")
      const wholeMiB = (preserve: string[] = []) => Math.floor(bytesFreedWithoutPrevious(home, preserve) / mib)
      try {
        expect(bytesFreedWithoutPrevious(home, [])).toBe(0)
        stamp("1", oldTree)
        stamp("2", newTree)
        fs.symlinkSync(dir("2"), path.join(cli, "CurrentVersion"))
        fs.symlinkSync(dir("1"), path.join(cli, "previous"))
        fill(path.join(dir("1"), "own"))
        fs.linkSync(path.join(dir("1"), "own"), path.join(dir("1"), "own-again"))
        fill(path.join(dir("2"), "shared"))
        fs.linkSync(path.join(dir("2"), "shared"), path.join(dir("1"), "shared"))
        expect(wholeMiB()).toBe(1)
        fill(copy(oldTree))
        fill(copy(newTree))
        expect(wholeMiB()).toBe(2)
        fill(path.join(cli, "cache", "node-compile", "entry"))
        expect(wholeMiB()).toBe(3)
        expect(wholeMiB(["1"])).toBe(0)

        vi.stubEnv("NODE_COMPILE_CACHE", path.join(home, "elsewhere"))
        const chosen = path.join(home, "elsewhere", "v22.24.0-arm64-0a1b2c3d-501", "0a1b2c3d")
        fill(chosen)
        fill(path.join(home, "elsewhere", "my-notes", "0a1b2c3d"))
        expect(wholeMiB()).toBe(4)

        const unreadable = path.join(dir("1"), "unreadable")
        fs.mkdirSync(unreadable, { mode: 0 })
        expect(wholeMiB()).toBe(4)
        fs.chmodSync(unreadable, 0o700)

        pruneOldVersions(0, { homeDir: home, releasePrevious: true })
        expect([path.join(dir("1"), "own"), copy(oldTree), chosen, path.join(cli, "cache", "node-compile")].filter((file) => fs.existsSync(file))).toEqual([])
        expect(fs.existsSync(copy(newTree))).toBe(true)
      } finally {
        vi.unstubAllEnvs()
        fs.rmSync(home, { recursive: true, force: true })
      }
    })
  })

  describe("pruneOldVersions", () => {
    it("deletes versions outside retention window via injected rmSync", async () => {
      const { pruneOldVersions } = await import("../../../heart/versioning/ouro-version-manager")

      const rmCalls: string[] = []
      const result = pruneOldVersions(3, {
        homeDir: "/Users/test",
        readdirSync: vi.fn().mockImplementation(() => [
          { name: "0.1.0-alpha.85", isDirectory: () => true },
          { name: "0.1.0-alpha.90", isDirectory: () => true },
          { name: "0.1.0-alpha.100", isDirectory: () => true },
          { name: "0.1.0-alpha.110", isDirectory: () => true },
          { name: "0.1.0-alpha.120", isDirectory: () => true },
        ]) as any,
        readlinkSync: vi.fn().mockImplementation((p: string) => {
          if (p.endsWith("CurrentVersion")) return "/Users/test/.ouro-cli/versions/0.1.0-alpha.120"
          if (p.endsWith("previous")) return "/Users/test/.ouro-cli/versions/0.1.0-alpha.110"
          throw new Error("ENOENT")
        }),
        rmSync: vi.fn().mockImplementation((p: string) => { rmCalls.push(p) }),
      })

      // Top 3: 120, 110, 100. current=120 (in top 3). previous=110 (in top 3).
      // Delete: alpha.85, alpha.90
      expect(new Set(result.deleted)).toEqual(new Set(["0.1.0-alpha.85", "0.1.0-alpha.90"]))
      expect(result.failed).toEqual([])
      expect(rmCalls).toContain("/Users/test/.ouro-cli/versions/0.1.0-alpha.85")
      expect(rmCalls).toContain("/Users/test/.ouro-cli/versions/0.1.0-alpha.90")
    })

    it("clears the compile cache, which keeps a copy for every version, and goes on when that fails", async () => {
      const { pruneOldVersions } = await import("../../../heart/versioning/ouro-version-manager")
      const cache = "/Users/test/.ouro-cli/cache/node-compile"
      const prune = (rmSync: (p: string) => void) => pruneOldVersions(1, {
        homeDir: "/Users/test",
        readdirSync: vi.fn().mockImplementation(() => [
          { name: "0.1.0-alpha.1", isDirectory: () => true },
          { name: "0.1.0-alpha.2", isDirectory: () => true },
        ]) as any,
        readlinkSync: vi.fn().mockReturnValue("/Users/test/.ouro-cli/versions/0.1.0-alpha.2"),
        rmSync: rmSync as any,
      })

      // With no version removed, nothing in it is stale.
      const kept: string[] = []
      pruneOldVersions(5, { homeDir: "/Users/test", readdirSync: vi.fn(() => []) as any, readlinkSync: vi.fn(() => ""), rmSync: (p) => { kept.push(String(p)) } })
      expect(kept).toEqual([])

      const removed: string[] = []
      prune((p) => { removed.push(p) })
      expect(removed).toEqual(["/Users/test/.ouro-cli/versions/0.1.0-alpha.1", cache])

      const result = prune((p) => { if (p === cache) throw new Error("ENOTEMPTY") })
      expect(result).toEqual({ kept: ["0.1.0-alpha.2"], deleted: ["0.1.0-alpha.1"], failed: [] })
    })

    it("clears what Node cached in the folder NODE_COMPILE_CACHE names, leaves the rest of it, and goes on when one won't go", async () => {
      const { pruneOldVersions } = await import("../../../heart/versioning/ouro-version-manager")
      const home = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-chosen-cache-"))
      const chosen = path.join(home, "elsewhere")
      const install = (n: number) => fs.mkdirSync(path.join(home, ".ouro-cli", "versions", `0.1.0-alpha.${n}`), { recursive: true })
      const cached = ["v22.23.4-arm64-73aff12c-0", "v24.1.0-x64-cd48915c"]
      const mine = ["my-notes", "v1.4.0-20261201", "v2.0.0-beta-1", "v22-backup", "v24.1.0-x64-20261201"]
      const fill = () => {
        [...cached, ...mine].forEach((name) => fs.mkdirSync(path.join(chosen, name), { recursive: true }))
        ;["02ab19ff", "7c01d2e3.cache", "7c01d2e3.cache.Xy12Zw"].forEach((name) => fs.writeFileSync(path.join(chosen, cached[0], name), ""))
        fs.writeFileSync(path.join(chosen, "v24.1.0-x64-20261201", "index.js"), "a release, not cached code")
      }
      try {
        vi.stubEnv("NODE_COMPILE_CACHE", chosen)
        install(1); install(2)
        expect(pruneOldVersions(1, { homeDir: home }).deleted).toEqual(["0.1.0-alpha.1"])

        fill()
        fs.writeFileSync(path.join(chosen, "v22.23.4-arm64-7e6acb7d-0"), "a file, not Node's folder")
        pruneOldVersions(1, { homeDir: home })
        expect(fs.readdirSync(chosen)).toEqual(expect.arrayContaining(cached))

        install(1)
        const rmSync = ((target: string, options: fs.RmOptions) => {
          if (target.endsWith(cached[0])) throw new Error("ENOTEMPTY")
          fs.rmSync(target, options)
        }) as typeof fs.rmSync
        expect(pruneOldVersions(1, { homeDir: home, rmSync }).failed).toEqual([])
        expect(fs.readdirSync(chosen).sort()).toEqual([...mine, cached[0], "v22.23.4-arm64-7e6acb7d-0"].sort())

        install(1)
        pruneOldVersions(1, { homeDir: home })
        expect(fs.readdirSync(chosen).sort()).toEqual([...mine, "v22.23.4-arm64-7e6acb7d-0"].sort())
      } finally {
        vi.unstubAllEnvs()
        fs.rmSync(home, { recursive: true, force: true })
      }
    })

    it("removes the Desk copies no kept version runs, and none when a kept version does not say which it runs", async () => {
      const { pruneOldVersions } = await import("../../../heart/versioning/ouro-version-manager")
      const home = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-desk-copies-"))
      const [first, second, third] = ["a", "b", "c"].map((c) => c.repeat(40))
      const copies = path.join(home, ".cache", "ouroboros", "desk")
      const versions = path.join(home, ".ouro-cli", "versions")
      const install = (n: number, stamp: string) => {
        const desk = path.join(versions, `0.1.0-alpha.${n}`, "node_modules", "@ouro.bot", "cli", "vendor", "desk")
        fs.mkdirSync(desk, { recursive: true })
        fs.writeFileSync(path.join(desk, ".ouro-desk.json"), stamp)
      }
      try {
        for (const name of [first, second, third, `${first}.partial-7`]) fs.mkdirSync(path.join(copies, name!), { recursive: true })
        install(1, JSON.stringify({ tree: first }))
        install(2, JSON.stringify({ tree: second }))
        install(3, "{}")
        fs.symlinkSync(path.join(versions, "0.1.0-alpha.3"), path.join(home, ".ouro-cli", "CurrentVersion"))

        expect(pruneOldVersions(2, { homeDir: home }).kept).toEqual(["0.1.0-alpha.2", "0.1.0-alpha.3"])
        expect(fs.readdirSync(copies)).toHaveLength(4)

        install(3, JSON.stringify({ tree: third }))
        pruneOldVersions(2, { homeDir: home })
        expect(fs.readdirSync(copies).sort()).toEqual([`${first}.partial-7`, second, third])
      } finally {
        fs.rmSync(home, { recursive: true, force: true })
      }
    })

    it("returns empty result when versions dir is missing or unreadable", async () => {
      const { pruneOldVersions } = await import("../../../heart/versioning/ouro-version-manager")

      const result = pruneOldVersions(3, {
        homeDir: "/Users/test",
        readdirSync: vi.fn().mockImplementation(() => { throw new Error("ENOENT") }) as any,
        readlinkSync: vi.fn(),
        rmSync: vi.fn(),
      })

      expect(result).toEqual({ kept: [], deleted: [], failed: [] })
    })

    it("captures per-version delete failures without aborting the rest", async () => {
      const { pruneOldVersions } = await import("../../../heart/versioning/ouro-version-manager")

      let callCount = 0
      const result = pruneOldVersions(2, {
        homeDir: "/Users/test",
        readdirSync: vi.fn().mockImplementation(() => [
          { name: "0.1.0-alpha.1", isDirectory: () => true },
          { name: "0.1.0-alpha.2", isDirectory: () => true },
          { name: "0.1.0-alpha.3", isDirectory: () => true },
          { name: "0.1.0-alpha.4", isDirectory: () => true },
        ]) as any,
        readlinkSync: vi.fn().mockImplementation(() => { throw new Error("ENOENT") }),
        rmSync: vi.fn().mockImplementation(() => {
          callCount++
          if (callCount === 1) throw new Error("permission denied")
        }),
      })

      // Top 2: alpha.4, alpha.3. Delete: alpha.1, alpha.2
      // First delete throws, second succeeds.
      expect(result.failed).toHaveLength(1)
      expect(result.failed[0]!.error).toBe("permission denied")
      expect(result.deleted).toHaveLength(1)
    })

    it("handles missing CurrentVersion / previous symlinks (no protection)", async () => {
      const { pruneOldVersions } = await import("../../../heart/versioning/ouro-version-manager")

      const rmCalls: string[] = []
      const result = pruneOldVersions(2, {
        homeDir: "/Users/test",
        readdirSync: vi.fn().mockImplementation(() => [
          { name: "0.1.0-alpha.1", isDirectory: () => true },
          { name: "0.1.0-alpha.2", isDirectory: () => true },
          { name: "0.1.0-alpha.3", isDirectory: () => true },
          { name: "0.1.0-alpha.4", isDirectory: () => true },
        ]) as any,
        readlinkSync: vi.fn().mockImplementation(() => { throw new Error("ENOENT") }),
        rmSync: vi.fn().mockImplementation((p: string) => { rmCalls.push(p) }),
      })

      // Top 2: alpha.4, alpha.3. Nothing protected. Delete: alpha.1, alpha.2
      expect(new Set(result.deleted)).toEqual(new Set(["0.1.0-alpha.1", "0.1.0-alpha.2"]))
    })

    it("filters out non-directory entries from the versions directory", async () => {
      const { pruneOldVersions } = await import("../../../heart/versioning/ouro-version-manager")

      const result = pruneOldVersions(2, {
        homeDir: "/Users/test",
        readdirSync: vi.fn().mockImplementation(() => [
          { name: "0.1.0-alpha.1", isDirectory: () => true },
          { name: ".DS_Store", isDirectory: () => false },
          { name: "0.1.0-alpha.2", isDirectory: () => true },
          { name: "0.1.0-alpha.3", isDirectory: () => true },
        ]) as any,
        readlinkSync: vi.fn().mockImplementation(() => { throw new Error("ENOENT") }),
        rmSync: vi.fn(),
      })

      expect(result.kept.length + result.deleted.length).toBe(3) // .DS_Store excluded
    })
  })
})
