import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { parseOuroCommand, runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"

const NOW = Date.parse("2026-12-24T00:00:00.000Z")
const WAITS = "stays on this version until 2026-12-31T00:00:00.000Z, then updates again; ouro update ends the wait now"
const EARLIER = { version: "v2-alpha.87", commit: "aaaaaaaaaaaaaaaa" }

let home: string
beforeEach(() => { home = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-versions-")) })
afterEach(() => fs.rmSync(home, { recursive: true, force: true }))

function v2Agent() {
  const root = path.join(home, "AgentBundles", "ada.ouro")
  fs.mkdirSync(root, { recursive: true })
  const lanes = { outward: { provider: "anthropic", model: "m" }, inner: { provider: "anthropic", model: "m" } }
  fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ version: 2, enabled: true, ...lanes, providerFallback: { outward: [], inner: [] } }))
}

/** A machine with `ouro` 2 (1 before it) and an ouro-v2 whose `--version --json` says `v2`; null is none installed. */
function machine(v2: Record<string, unknown> | string | null, overrides: Partial<OuroCliDeps> = {}) {
  const did: string[] = []
  const exitCodes: number[] = []
  const deps = {
    socketPath: "/tmp/ouro-test.sock",
    homeDir: home,
    bundlesRoot: path.join(home, "AgentBundles"),
    now: () => NOW,
    writeStdout: vi.fn(),
    setExitCode: (code: number) => { exitCodes.push(code) },
    sendCommand: vi.fn(async () => { throw new Error("no daemon") }),
    getCurrentCliVersion: () => "0.1.0-alpha.2",
    getPreviousCliVersion: () => "0.1.0-alpha.1",
    listCliVersions: () => ["0.1.0-alpha.2", "0.1.0-alpha.1"],
    activateCliVersion: (version: string) => { did.push(`ouro ${version}`) },
    captureV2Command: async () => v2 === null ? null : typeof v2 === "string"
      ? { exitCode: 1, stdout: "", stderr: v2 }
      : { exitCode: 0, stdout: JSON.stringify({ data: { version: "v2-alpha.88", commit: "bbbbbbbbbbbbbbbb", ...v2 } }), stderr: "" },
    runV2Command: async (_name: string, args: string[]) => { if (v2 === null) return null; did.push(`ouro-v2 ${args.join(" ")}`); return 0 },
    ...overrides,
  } as unknown as OuroCliDeps
  return { deps, did, exitCodes }
}

const NOTHING_EARLIER: Partial<OuroCliDeps> = { getPreviousCliVersion: () => null }

describe("ouro version", () => {
  it("shows both programs and what a rollback returns each to", async () => {
    const { deps } = machine({ previous: EARLIER, hold: null })
    expect(await runOuroCli(["version"], deps)).toBe([
      "ouro 0.1.0-alpha.2",
      "  ouro rollback returns to: 0.1.0-alpha.1",
      "ouro-v2 v2-alpha.88 (bbbbbbbbb)",
      "  ouro rollback returns to: v2-alpha.87 (aaaaaaaaa)",
    ].join("\n"))
  })

  it("says until when each one waits, and what else is kept", async () => {
    const { deps } = machine({ previous: { version: null, commit: "cccccccccccc" }, hold: { from: "v2-alpha.89", until: "2026-12-31T00:00:00.000Z" } }, {
      listCliVersions: () => ["0.1.0-alpha.2", "0.1.0-alpha.1", "0.1.0-alpha.0"],
      readVersionIntent: () => ({ schemaVersion: 1, mode: "pinned", targetVersion: "0.1.0-alpha.2", pinnedAt: "2026-12-24T00:00:00.000Z", reason: "rollback" }),
    })
    expect(await runOuroCli(["version"], deps)).toBe([
      "ouro 0.1.0-alpha.2",
      "  ouro rollback returns to: 0.1.0-alpha.1",
      "  also kept here: 0.1.0-alpha.0",
      `  ${WAITS}`,
      "ouro-v2 v2-alpha.88 (bbbbbbbbb)",
      "  ouro rollback returns to: ccccccccc",
      `  ${WAITS}`,
    ].join("\n"))
  })

  it.each<[string, Record<string, unknown> | string, string]>([
    ["keeps no earlier build", { previous: null, hold: null }, "  ouro rollback returns to: nothing, no earlier build is kept"],
    ["is too old to say", {}, "  ouro rollback returns to: nothing, this build is too old to go back by itself"],
    ["fails", "no disk", "ouro-v2: couldn't read its version: no disk"],
    ["says nothing", "", "ouro-v2: couldn't read its version: it gave no answer"],
  ])("says so when ouro-v2 %s", async (_name, v2, line) => {
    expect((await runOuroCli(["version"], machine(v2).deps)).split("\n").at(-1)).toBe(line)
  })

  it("shows ouro alone without ouro-v2, and fails when an agent needs it", async () => {
    const bare = { ...NOTHING_EARLIER, getCurrentCliVersion: undefined, listCliVersions: undefined, now: undefined }
    expect(await runOuroCli(["version"], machine(null, bare).deps)).toMatch(/^ouro \S+.*\n {2}ouro rollback returns to: nothing, no earlier version is kept$/)
    v2Agent()
    const { deps } = machine(null)
    await expect(runOuroCli(["version"], deps)).rejects.toMatchObject({ code: "v2-missing", message: expect.stringContaining("ada runs on ouro-v2") })
    expect(deps.writeStdout).toHaveBeenCalledWith(expect.stringContaining("ouro 0.1.0-alpha.2"))
  })

  it("replaces `versions`, and takes no other words", () => {
    expect(() => parseOuroCommand(["versions"])).toThrow("`ouro versions` was removed. Run this instead: ouro version")
    expect(() => parseOuroCommand(["version", "1"])).toThrow("Usage: ouro version")
  })
})

it("doesn't go back to a release that failed its checks here", async () => {
  fs.mkdirSync(path.join(home, ".ouro-cli"), { recursive: true })
  fs.writeFileSync(path.join(home, ".ouro-cli", "update-state.json"), JSON.stringify({ schemaVersion: 1, lastRunAt: "2026-12-24T00:00:00.000Z", outcome: "rolled-back", currentVersion: "0.1.0-alpha.2", failedVersions: ["0.1.0-alpha.1"], consecutiveFailures: 1 }))
  const { deps, did } = machine({ previous: EARLIER, hold: null })
  expect(await runOuroCli(["version"], deps)).toContain("returns to: nothing, no earlier version is kept\n  also kept here: 0.1.0-alpha.1")
  expect(await runOuroCli(["rollback"], deps)).toContain("ouro: no previous version is kept here")
  expect(did).toEqual(["ouro-v2 rollback"])
})

it.each([
  ["after a refused or failed install", null, []],
  ["after an update that was undone", "0.1.0-alpha.3", ["0.1.0-alpha.3"]],
])("goes back by download to a previous version an update removed to make room, %s", async (_when, linked, failedVersions) => {
  fs.mkdirSync(path.join(home, ".ouro-cli"), { recursive: true })
  fs.writeFileSync(path.join(home, ".ouro-cli", "update-state.json"), JSON.stringify({ schemaVersion: 1, lastRunAt: "2026-12-24T00:00:00.000Z", outcome: "install-failed", currentVersion: "0.1.0-alpha.2", removedPrevious: "0.1.0-alpha.1", failedVersions, consecutiveFailures: 1 }))
  const installCliVersion = vi.fn(async () => {})
  const { deps, did } = machine(null, { getPreviousCliVersion: () => linked, listCliVersions: () => ["0.1.0-alpha.2", ...failedVersions], installCliVersion })
  expect(await runOuroCli(["version"], deps)).toContain("ouro rollback returns to: 0.1.0-alpha.1, which it downloads again: an update removed it to make room")
  await runOuroCli(["rollback"], deps)
  expect(installCliVersion).toHaveBeenCalledWith("0.1.0-alpha.1")
  expect(did).toEqual(["ouro 0.1.0-alpha.1"])
})

describe("ouro rollback with ouro-v2 here", () => {
  it("takes both programs back, ouro-v2 last, and says how long ouro stays", async () => {
    const { deps, did, exitCodes } = machine({ previous: EARLIER, hold: null })
    expect(await runOuroCli(["rollback"], deps)).toBe(`ouro: rolled back to 0.1.0-alpha.1 (was 0.1.0-alpha.2). It ${WAITS}`)
    expect(did).toEqual(["ouro 0.1.0-alpha.1", "ouro-v2 rollback"])
    expect(exitCodes).toEqual([])
  })

  it("takes back only the program a named version belongs to", async () => {
    const v2 = machine({ previous: EARLIER, hold: null })
    await runOuroCli(["rollback", "v2-alpha.70"], v2.deps)
    expect(v2.did).toEqual(["ouro-v2 update --version v2-alpha.70"])
    const ouro = machine({ previous: EARLIER, hold: null }, { listCliVersions: undefined })
    await runOuroCli(["rollback", "0.1.0-alpha.2800"], ouro.deps)
    expect(ouro.did).toEqual(["ouro 0.1.0-alpha.2800"])
  })

  it("keeps the installed version, and the one before it, when that is the one named", async () => {
    const { deps, did, exitCodes } = machine(null)
    expect(await runOuroCli(["rollback", "0.1.0-alpha.2"], deps)).toBe(`ouro: 0.1.0-alpha.2 is already installed. It ${WAITS}`)
    expect(did).toEqual([])
    expect(exitCodes).toEqual([])
  })

  it("still takes ouro-v2 back when ouro can't, and exits 1", async () => {
    const { deps, did, exitCodes } = machine({ previous: EARLIER, hold: null }, { activateCliVersion: () => { throw "disk full" } })
    expect(await runOuroCli(["rollback"], deps)).toBe("ouro: not rolled back: disk full\nTo try ouro again, run ouro rollback 0.1.0-alpha.1. A plain ouro rollback would act on ouro-v2 too.")
    expect(did).toEqual(["ouro-v2 rollback"])
    expect(exitCodes).toEqual([1])
  })

  it("stops v1's daemon only after everything else is done and said", async () => {
    const { deps, did } = machine({ previous: EARLIER, hold: null }, {
      writeStdout: (text: string) => { did.push(`said ${text.slice(0, 17)}`) },
      sendCommand: vi.fn(async (_socket: string, { kind }: { kind: string }) => { did.push(kind); return { ok: true } }),
    })
    await runOuroCli(["rollback"], deps)
    expect(did).toEqual(["ouro 0.1.0-alpha.1", "said ouro: rolled back", "ouro-v2 rollback", "daemon.stop"])
  })

  it.each<[string, Partial<OuroCliDeps>, unknown]>([
    ["what it followed before", { readVersionIntent: () => ({ schemaVersion: 1, mode: "pinned", targetVersion: "0.1.0-alpha.2", pinnedAt: "2026-12-23T00:00:00.000Z", reason: "rollback" }) }, { mode: "pinned", targetVersion: "0.1.0-alpha.2" }],
    ["the newest release when it followed nothing", { readVersionIntent: () => null }, { mode: "latest", targetVersion: "0.1.0-alpha.2" }],
    ["the newest release when no version is known", { getCurrentCliVersion: () => null }, { mode: "latest", targetVersion: "0.1.0-alpha.1" }],
  ])("follows %s again when the switch fails, and leaves the daemon running", async (_name, overrides, before) => {
    const writeVersionIntent = vi.fn()
    const { deps } = machine(null, {
      activateCliVersion: () => { throw new Error("disk full") },
      installOuroCommand: () => ({ installed: true, scriptPath: "/bin/ouro", pathReady: true, shellProfileUpdated: null }),
      writeVersionIntent,
      ...overrides,
    })
    expect(await runOuroCli(["rollback"], deps)).toBe("ouro: not rolled back: disk full")
    expect(writeVersionIntent).toHaveBeenLastCalledWith(expect.objectContaining(before as object))
    expect(deps.sendCommand).not.toHaveBeenCalledWith(expect.anything(), { kind: "daemon.stop" })
  })

  it("passes on ouro-v2's failure", async () => {
    const { deps, exitCodes } = machine({ previous: EARLIER, hold: null }, { runV2Command: async () => 3 })
    expect(await runOuroCli(["rollback"], deps)).toContain("ouro-v2: not rolled back. To try it again, run ouro rollback v2-alpha.87. A plain ouro rollback would act on ouro too.")
    const fromSource = machine({ previous: { commit: "aaaaaaaaaaaaaaaa" }, hold: null }, { runV2Command: async () => 3 })
    expect(await runOuroCli(["rollback"], fromSource.deps)).toContain("To try it again, run ouro rollback v2.")
    expect(exitCodes).toEqual([1, 3])
    exitCodes.length = 0
    await runOuroCli(["rollback", "v2-alpha.70"], deps)
    expect(exitCodes).toEqual([3])
  })

  it("takes ouro-v2 alone back to the build it had before", async () => {
    const { deps, did } = machine({ previous: EARLIER, hold: null })
    await runOuroCli(["rollback", "v2"], deps)
    expect(did).toEqual(["ouro-v2 rollback"])
  })

  it("takes ouro-v2 back alone when ouro has nothing earlier", async () => {
    const { deps, did, exitCodes } = machine({ previous: EARLIER, hold: null }, { getPreviousCliVersion: () => "0.1.0-alpha.2" })
    expect(await runOuroCli(["rollback"], deps)).toContain("ouro: no previous version is kept here, so it stays as it is")
    expect(did).toEqual(["ouro-v2 rollback"])
    expect(exitCodes).toEqual([])
  })

  it.each<[string, Record<string, unknown> | string, Partial<OuroCliDeps>, string, number[]]>([
    ["keeps nothing earlier", { previous: null, hold: null }, {}, "no earlier build is kept here", []],
    ["is too old for it", {}, {}, "this build is too old to go back by itself", []],
    ["can't be read", "no disk", {}, "couldn't read its version (no disk)", [1]],
    ["and ouro keep nothing earlier", { previous: null, hold: null }, NOTHING_EARLIER, "no earlier build is kept here", [1, 1]],
  ])("leaves ouro-v2 when it %s", async (_name, v2, overrides, why, codes) => {
    const { deps, did, exitCodes } = machine(v2, overrides)
    expect(await runOuroCli(["rollback"], deps)).toContain(`ouro-v2: ${why}, so it stays as it is. To go back to a release, name it: ouro rollback v2-<release>`)
    expect(did.filter((step) => step.startsWith("ouro-v2"))).toEqual([])
    expect(exitCodes).toEqual(codes)
  })

  it("says how to install ouro-v2 when it is missing and needed", async () => {
    await expect(runOuroCli(["rollback", "v2-alpha.70"], machine(null).deps)).rejects.toMatchObject({ code: "v2-missing", message: expect.stringContaining("v2-alpha.70 needs ouro-v2") })
    v2Agent()
    const { deps, did, exitCodes } = machine(null)
    expect(await runOuroCli(["rollback"], deps)).toContain("ouro-v2: not rolled back: ada runs on ouro-v2, and it isn't on this terminal's PATH")
    expect(exitCodes).toEqual([1])
    expect(did).toEqual(["ouro 0.1.0-alpha.1"])
  })
})
