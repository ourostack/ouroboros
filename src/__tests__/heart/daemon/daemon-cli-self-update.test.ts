import type { VersionIntent } from "../../../heart/versioning/version-intent"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const mocks = vi.hoisted(() => ({
  applyPendingUpdates: vi.fn(async () => ({ updated: [] })),
  registerUpdateHook: vi.fn(),
}))

vi.mock("../../../heart/versioning/update-hooks", () => ({
  applyPendingUpdates: (...a: any[]) => mocks.applyPendingUpdates(...a),
  registerUpdateHook: (...a: any[]) => mocks.registerUpdateHook(...a),
  getRegisteredHooks: vi.fn(() => []),
  clearRegisteredHooks: vi.fn(),
}))

vi.mock("../../../heart/daemon/hooks/bundle-meta", () => ({
  bundleMetaHook: vi.fn(),
}))

import { parseOuroCommand, runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"

function makeDeps(overrides?: Partial<OuroCliDeps>): OuroCliDeps {
  return {
    socketPath: "/tmp/ouro-test.sock",
    sendCommand: vi.fn(),
    startDaemonProcess: vi.fn(async () => ({ pid: 123 })),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn(async () => false),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => "/tmp/pending.jsonl"),
    setExitCode: vi.fn(),
    ...overrides,
  }
}

describe("ouro self-update: parsing", () => {
  it("parses the interactive and unattended forms", () => {
    expect(parseOuroCommand(["self-update"])).toEqual({ kind: "self-update" })
    expect(parseOuroCommand(["self-update", "--unattended"])).toEqual({ kind: "self-update", unattended: true })
  })

  it("rejects unknown flags", () => {
    expect(() => parseOuroCommand(["self-update", "--force"])).toThrow("Usage: ouro self-update [--unattended]")
  })
})

describe("ouro self-update: execution", () => {
  it("reports the pass and installs the updater agent afterwards", async () => {
    const order: string[] = []
    const deps = makeDeps({
      runSelfUpdate: vi.fn(async () => { order.push("update"); return { outcome: "updated" as const, summary: "updated a -> b via github" } }),
      ensureUpdaterAgent: vi.fn(() => { order.push("agent"); return "installed" as const }),
    })

    const result = await runOuroCli(["self-update"], deps)

    expect(result).toBe("self-update: updated: updated a -> b via github\nunattended updater: installed (runs hourly and at login)")
    expect(order).toEqual(["update", "agent"])
    expect(deps.setExitCode).not.toHaveBeenCalled()
  })

  it.each(["rolled-back", "check-timed-out"] as const)("exits 1 for %s and notes a pending reload", async (outcome) => {
    const deps = makeDeps({
      runSelfUpdate: vi.fn(async () => ({ outcome, summary: "staying on a" })),
      ensureUpdaterAgent: vi.fn(() => "written-reload-pending" as const),
    })

    const result = await runOuroCli(["self-update", "--unattended"], deps)

    expect(result).toBe(`self-update: ${outcome}: staying on a\nunattended updater: refreshed; reloads on the next interactive run`)
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
  })

  it("says when the platform has no unattended updater, but not in unattended runs", async () => {
    const run = vi.fn(async () => ({ outcome: "current" as const, summary: "current at b" }))
    const interactive = makeDeps({ runSelfUpdate: run, ensureUpdaterAgent: vi.fn(() => null) })
    expect(await runOuroCli(["self-update"], interactive)).toBe("self-update: current: current at b\nunattended updater: not available on this platform")

    const unattended = makeDeps({ runSelfUpdate: run, ensureUpdaterAgent: vi.fn(() => null) })
    expect(await runOuroCli(["self-update", "--unattended"], unattended)).toBe("self-update: current: current at b")

    const unchanged = makeDeps({ runSelfUpdate: run, ensureUpdaterAgent: vi.fn(() => "unchanged" as const) })
    expect(await runOuroCli(["self-update"], unchanged)).toBe("self-update: current: current at b")

    const noAgent = makeDeps({ runSelfUpdate: run })
    expect(await runOuroCli(["self-update"], noAgent)).toBe("self-update: current: current at b")
  })

  it("keeps the update result when the agent cannot be installed", async () => {
    const deps = makeDeps({
      runSelfUpdate: vi.fn(async () => ({ outcome: "busy" as const, summary: "another ouro self-update is already running" })),
      ensureUpdaterAgent: vi.fn(() => { throw new Error("launchctl: permission denied") }),
    })
    expect(await runOuroCli(["self-update"], deps)).toBe(
      "self-update: busy: another ouro self-update is already running\nunattended updater: could not install: launchctl: permission denied",
    )
  })

  it("leaves the hourly job to ouro-v2 where every agent runs there, and says so", async () => {
    const deps = makeDeps({
      runSelfUpdate: vi.fn(async () => ({ outcome: "current" as const, summary: "current at b" })),
      ensureUpdaterAgent: () => "left-to-ouro-v2",
      readMacUpdates: () => ({ by: "ouro-v2", works: true }),
    })
    expect(await runOuroCli(["self-update"], deps)).toBe(
      "self-update: current: current at b\nunattended updater: ouro-v2's hourly update job updates `ouro` here, so none of its own was installed",
    )
    expect(await runOuroCli(["self-update", "status"], { ...deps, hostSelfUpdate: { read: () => null, write: vi.fn() } }))
      .toContain("unattended updates on this Mac: on")
  })

  it("does nothing unattended while an agent holds updates, and still updates by hand", async () => {
    const runSelfUpdate = vi.fn(async () => ({ outcome: "current" as const, summary: "current at b" }))
    const deps = makeDeps({ runSelfUpdate, readMacUpdates: () => ({ by: "held", heldBy: "slugger" }) })
    expect(await runOuroCli(["self-update", "--unattended"], deps)).toBe("self-update: held: `autoUpdate` is off for slugger; `ouro update` updates by hand")
    expect(runSelfUpdate).not.toHaveBeenCalled()
    expect(deps.setExitCode).not.toHaveBeenCalled()
    await runOuroCli(["self-update"], deps)
    expect(runSelfUpdate).toHaveBeenCalledOnce()
  })

  it("fails clearly when the runtime has no self-update", async () => {
    const deps = makeDeps()
    expect(await runOuroCli(["self-update"], deps)).toBe("self-update is not available in this runtime")
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
  })
})

describe("ouro status: update line", () => {
  it("reports version drift in text and JSON from the live answer, without repairing it", async () => {
    const deps = makeDeps({
      sendCommand: vi.fn(async () => ({ ok: true, data: { overview: { version: "running" }, workers: [], senses: [] } })),
      getCurrentCliVersion: () => "linked",
      readVersionIntent: () => ({ schemaVersion: 1, mode: "latest", targetVersion: "recorded" }),
      activateCliVersion: vi.fn(), writeVersionIntent: vi.fn(),
    })
    expect(await runOuroCli(["status"], deps)).toContain("running running; CurrentVersion linked; recorded in version-intent.json: recorded")
    expect(JSON.parse(await runOuroCli(["status", "--json"], deps)).versionDrift)
      .toEqual({ running: "running", currentVersion: "linked", recorded: "recorded" })
    deps.readVersionIntent = () => { throw new Error("invalid version intent") }
    expect(await runOuroCli(["status"], deps)).toContain("invalid version intent")
    deps.getCurrentCliVersion = () => "running"
    deps.readVersionIntent = () => ({ schemaVersion: 1, mode: "latest", targetVersion: "running" })
    expect(await runOuroCli(["status"], deps)).not.toContain("Version mismatch")
    expect(deps.activateCliVersion).not.toHaveBeenCalled()
    expect(deps.writeVersionIntent).not.toHaveBeenCalled()
  })

  it("still explains a missing link or record when the daemon doesn't answer", async () => {
    const deps = makeDeps({
      sendCommand: vi.fn(async () => { throw Object.assign(new Error("not running"), { code: "ENOENT" }) }),
      healthFilePath: "/nonexistent/daemon-health.json",
      getCurrentCliVersion: () => "0.1.0-alpha.7",
      readVersionIntent: () => null,
    })
    expect(await runOuroCli(["status"], deps)).toContain("running unknown; CurrentVersion 0.1.0-alpha.7; recorded in version-intent.json: missing")
    deps.getCurrentCliVersion = () => null
    deps.readVersionIntent = () => { throw "unreadable record" }
    expect(await runOuroCli(["status"], deps)).toContain("CurrentVersion missing; recorded in version-intent.json: unreadable record")
  })

  it("appends the update line when the daemon is down", async () => {
    const deps = makeDeps({
      sendCommand: vi.fn(async () => { throw Object.assign(new Error("connect ENOENT /tmp/ouro-test.sock"), { code: "ENOENT" }) }),
      readUpdateStatusLine: () => "Updates: current at 0.1.0-alpha.896 (checked 5m ago via github)",
      healthFilePath: "/nonexistent/daemon-health.json",
    })

    const result = await runOuroCli(["status"], deps)

    expect(result.endsWith("\n\nUpdates: current at 0.1.0-alpha.896 (checked 5m ago via github)")).toBe(true)
  })

  it("leaves status untouched when the update line is unavailable or throws", async () => {
    const down = () => vi.fn(async () => { throw Object.assign(new Error("connect ENOENT /tmp/ouro-test.sock"), { code: "ENOENT" }) })
    const none = await runOuroCli(["status"], makeDeps({ sendCommand: down(), readUpdateStatusLine: () => null, healthFilePath: "/nonexistent/h.json" }))
    const throwing = await runOuroCli(["status"], makeDeps({ sendCommand: down(), readUpdateStatusLine: () => { throw new Error("bad") }, healthFilePath: "/nonexistent/h.json" }))
    expect(none).not.toContain("Updates:")
    expect(throwing).toBe(none)
  })

  it("appends the update line to a running daemon's status", async () => {
    const deps = makeDeps({
      sendCommand: vi.fn(async () => ({ ok: true, summary: "daemon running" })),
      readUpdateStatusLine: () => "Updates: needs attention: unreachable 1h ago on 0.1.0-alpha.805: no release source answered",
    })
    const result = await runOuroCli(["status"], deps)
    expect(result).toContain("\n\nUpdates: needs attention: unreachable")
  })
})

describe("ouro update", () => {
  let home = ""
  beforeEach(() => { home = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-update-")) })
  afterEach(() => { fs.rmSync(home, { recursive: true, force: true }) })

  /** A machine with an older `ouro` and ouro-v2; `overrides` changes how either answers. */
  function machine(overrides: Partial<OuroCliDeps> = {}) {
    const versions = { ouro: "old", v2: "old" }
    const printed: string[] = []
    const exitCodes: number[] = []
    const deps = makeDeps({
      homeDir: home,
      bundlesRoot: path.join(home, "AgentBundles"),
      writeStdout: (text) => { printed.push(text) },
      setExitCode: (code) => { exitCodes.push(code) },
      runSelfUpdate: vi.fn(async () => { versions.ouro = "new"; return { outcome: "updated" as const, summary: "updated old -> new via npm" } }),
      ensureUpdaterAgent: () => null,
      checkForCliUpdate: async () => ({ available: true, latestVersion: "new" }),
      runV2Command: vi.fn(async (_name, args) => { if (!args.includes("--check")) versions.v2 = "new"; printed.push(`ouro-v2 ${args.join(" ")}`); return 0 }),
      ...overrides,
    })
    return { deps, versions, printed, exitCodes }
  }

  function v2Agent() {
    const root = path.join(home, "AgentBundles", "ada.ouro")
    fs.mkdirSync(root, { recursive: true })
    const lanes = { outward: { provider: "anthropic", model: "m" }, inner: { provider: "anthropic", model: "m" } }
    fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ version: 2, enabled: true, ...lanes, providerFallback: { outward: [], inner: [] } }))
  }

  it("takes --check or one installed version", () => {
    expect(parseOuroCommand(["update"])).toEqual({ kind: "update" })
    expect(parseOuroCommand(["update", "--check"])).toEqual({ kind: "update", check: true })
    expect(() => parseOuroCommand(["update", "now"])).toThrow("Usage: ouro update [--check]")
    expect(() => parseOuroCommand(["update", "--check", "1.2.3"])).toThrow("Usage:")
    expect(() => parseOuroCommand(["update", "../1.2.3"])).toThrow("Usage:")
  })

  it("an installed switch touches only ouro and fails if the pass couldn't switch", async () => {
    const version = "0.1.0-alpha.920"
    const { deps, exitCodes } = machine()
    expect(await runOuroCli(["update", version], deps)).toContain("updated")
    expect(deps.runSelfUpdate).toHaveBeenCalledWith(version)
    vi.mocked(deps.runSelfUpdate!).mockResolvedValueOnce({ outcome: "busy", summary: "another update is running" })
    expect(await runOuroCli(["update", version], deps)).toContain("not switched")
    expect(exitCodes).toEqual([1])
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it("leaves both programs current, and says so for each", async () => {
    v2Agent()
    const { deps, versions, printed, exitCodes } = machine()
    await runOuroCli(["update"], deps)
    expect(versions).toEqual({ ouro: "new", v2: "new" })
    expect(printed).toEqual(["Updating ouro. This can take a few minutes.", "ouro: updated old -> new via npm", "Updating ouro-v2.", "ouro-v2 update"])
    expect(exitCodes).toEqual([])
  })

  it("installs v1's hourly updater where it is missing", async () => {
    const { deps, printed } = machine({ ensureUpdaterAgent: () => "installed" })
    await runOuroCli(["update"], deps)
    expect(printed[1]).toBe("ouro: updated old -> new via npm\nunattended updater: installed (runs hourly and at login)")
  })

  it.each<[string, Partial<OuroCliDeps>, string]>([
    ["says it failed", { runSelfUpdate: async () => ({ outcome: "unreachable", summary: "no release source answered" }) }, "ouro: not updated: no release source answered"],
    ["throws", { runSelfUpdate: async () => { throw new Error("disk full") } }, "ouro: not updated: disk full"],
    ["throws something else", { runSelfUpdate: async () => { throw "disk full" } }, "ouro: not updated: disk full"],
    ["can't update itself", { runSelfUpdate: undefined }, "ouro: not updated: it can't update itself in this runtime"],
  ])("still updates ouro-v2 when ouro %s, and exits 1", async (_name, overrides, says) => {
    const { deps, versions, printed, exitCodes } = machine(overrides)
    await runOuroCli(["update"], deps)
    expect(printed[1]).toBe(says)
    expect(versions.v2).toBe("new")
    expect(exitCodes).toEqual([1])
  })

  it("passes on ouro-v2's failure after ouro is updated", async () => {
    const { deps, versions, exitCodes } = machine({ runV2Command: async () => 1 })
    await runOuroCli(["update"], deps)
    expect(versions.ouro).toBe("new")
    expect(exitCodes).toEqual([1])
  })

  it("updates ouro alone where neither ouro-v2 nor an agent on it is here", async () => {
    const { deps, versions, exitCodes } = machine({ runV2Command: async () => null })
    await runOuroCli(["update"], deps)
    expect(versions.ouro).toBe("new")
    expect(exitCodes).toEqual([])
  })

  it.each([[["update"], "ouro-v2 wasn't updated"], [["update", "--check"], "ouro-v2 wasn't checked"]])("says how to install ouro-v2 when an agent needs it: %j", async (args, effect) => {
    v2Agent()
    const { deps } = machine({ runV2Command: async () => null })
    await expect(runOuroCli(args, deps)).rejects.toMatchObject({ code: "v2-missing", message: expect.stringContaining(`so ${effect}.\nTo install it`) })
  })

  it("installs no second ouro-v2 beside the one an agent runs from, kept somewhere else", async () => {
    v2Agent()
    const state = path.join(home, "AgentBundles", "ada.ouro", "state")
    fs.mkdirSync(state)
    fs.writeFileSync(path.join(state, "daemon.json"), JSON.stringify({ pid: process.pid }))
    const installOuroV2 = vi.fn()
    const { deps } = machine({ runV2Command: async () => null, installOuroV2 })
    await expect(runOuroCli(["update"], deps)).rejects.toMatchObject({ code: "v2-missing", message: expect.stringMatching(/#install-a-release\nIf it is installed somewhere else, add its folder to PATH instead\./) })
    expect(installOuroV2).not.toHaveBeenCalled()
  })

  it("installs ouro-v2 when an agent needs it, and only looks with --check", async () => {
    v2Agent()
    const installOuroV2 = vi.fn(async () => undefined)
    const { deps, exitCodes } = machine({ runV2Command: async () => null, installOuroV2 })
    await expect(runOuroCli(["update", "--check"], deps)).rejects.toMatchObject({ code: "v2-missing" })
    expect(installOuroV2).not.toHaveBeenCalled()
    await runOuroCli(["update"], deps)
    expect(installOuroV2).toHaveBeenCalledOnce()
    expect(exitCodes).toEqual([])
  })

  it("changes nothing with --check", async () => {
    const { deps, versions, printed, exitCodes } = machine()
    await runOuroCli(["update", "--check"], deps)
    expect(versions).toEqual({ ouro: "old", v2: "old" })
    expect(deps.runSelfUpdate).not.toHaveBeenCalled()
    expect(printed).toEqual(["ouro: update available: new", "ouro-v2 update --check"])
    expect(exitCodes).toEqual([])
  })

  it.each([
    ["0.1.0-alpha.1836", false],
    ["0.1.0-alpha.2884", true],
  ] as const)("--check can't confirm the installed version is current when only the npm mirror reports %s", async (latestVersion, available) => {
    const { deps, printed, exitCodes } = machine({
      getCurrentCliVersion: () => "0.1.0-alpha.2884",
      checkForCliUpdate: async () => ({ available, latestVersion, unanswered: ["npmjs", "github"] }),
    })
    await runOuroCli(["update", "--check"], deps)
    expect({ printed, exitCodes }).toEqual({
      printed: ["ouro: couldn't check the latest release on npmjs or GitHub. The npm mirror may be out of date. Retry: ouro update --check", "ouro-v2 update --check"],
      exitCodes: [1],
    })
  })

  it.each<[string, Partial<OuroCliDeps>, string, number[]]>([
    ["current", { checkForCliUpdate: async () => ({ available: false, latestVersion: "old" }) }, "ouro: up to date (latest old)", []],
    ["newer than the build that asks", { getCurrentCliVersion: () => "0.1.0-alpha.2", checkForCliUpdate: async () => ({ available: true, latestVersion: "0.1.0-alpha.2" }) }, "ouro: up to date (latest 0.1.0-alpha.2)", []],
    ["current according to npmjs alone", { checkForCliUpdate: async () => ({ available: false, latestVersion: "0.1.0-alpha.2", unanswered: ["github"] }) }, "ouro: up to date (latest 0.1.0-alpha.2)", []],
    ["current according to GitHub alone", { checkForCliUpdate: async () => ({ available: false, latestVersion: "0.1.0-alpha.2", unanswered: ["npmjs"] }) }, "ouro: up to date (latest 0.1.0-alpha.2)", []],
    ["behind the mirror despite running a newer build", { getCurrentCliVersion: () => "0.1.0-alpha.1", checkForCliUpdate: async () => ({ available: false, latestVersion: "0.1.0-alpha.2", unanswered: ["npmjs", "github"] }) }, "ouro: update available: 0.1.0-alpha.1 -> 0.1.0-alpha.2", []],
    ["behind", { getCurrentCliVersion: () => "0.1.0-alpha.1", checkForCliUpdate: async () => ({ available: true, latestVersion: "0.1.0-alpha.2" }) }, "ouro: update available: 0.1.0-alpha.1 -> 0.1.0-alpha.2", []],
    ["pinned", { readVersionIntent: () => ({ schemaVersion: 1, mode: "pinned", targetVersion: "older", pinnedAt: "2999-01-01T00:00:00.000Z" }) }, "ouro: update available: new, but ouro stays on older until 2999-01-08T00:00:00.000Z because of a rollback: ouro update ends the wait", []],
    ["past its pin", { readVersionIntent: () => ({ schemaVersion: 1, mode: "pinned", targetVersion: "older", pinnedAt: "2020-01-01T00:00:00.000Z" }) }, "ouro: update available: new", []],
    ["offline", { checkForCliUpdate: async () => ({ available: false, error: "fetch failed" }) }, "ouro: couldn't check: fetch failed", [1]],
    ["silent about why", { checkForCliUpdate: async () => ({ available: false }) }, "ouro: couldn't check: no release source answered", [1]],
    ["broken", { checkForCliUpdate: async () => { throw new Error("no npm") } }, "ouro: couldn't check: no npm", [1]],
    ["unable to look", { checkForCliUpdate: undefined }, "ouro: couldn't check: it can't look for updates in this runtime", [1]],
  ])("--check says when ouro is %s", async (_name, overrides, says, codes) => {
    const { deps, printed, exitCodes } = machine(overrides)
    await runOuroCli(["update", "--check"], deps)
    expect(printed).toEqual([says, "ouro-v2 update --check"])
    expect(exitCodes).toEqual(codes)
  })
  it.each([[undefined, ""], ["0.1.0-alpha.1", " on 0.1.0-alpha.1"]])("--check says a release that failed here won't be installed (installed: %s)", async (installed, on) => {
    fs.mkdirSync(path.join(home, ".ouro-cli"))
    fs.writeFileSync(path.join(home, ".ouro-cli", "update-state.json"), JSON.stringify({ schemaVersion: 1, lastRunAt: "2026-12-24T00:00:00.000Z", outcome: "rolled-back", failedVersions: ["0.1.0-alpha.2"] }))
    const { deps, printed } = machine({ getCurrentCliVersion: () => installed ?? null, checkForCliUpdate: async () => ({ available: true, latestVersion: "0.1.0-alpha.2" }) })
    await runOuroCli(["update", "--check"], deps)
    expect(printed[0]).toBe(`ouro: 0.1.0-alpha.2 is out, but it failed its checks on this machine, so ouro stays${on} until a newer release`)
  })

  it("--check counts a pin without a date from now, as the update does", async () => {
    const { deps, printed } = machine({ readVersionIntent: () => ({ schemaVersion: 1, mode: "pinned", targetVersion: "older" }) })
    await runOuroCli(["update", "--check"], deps)
    expect(printed[0]).toContain("but ouro stays on older until ")
  })

  it("still updates ouro-v2 when ouro is pinned or busy, and counts neither as a failure", async () => {
    for (const outcome of ["pinned", "busy"] as const) {
      const { deps, versions, exitCodes } = machine({ runSelfUpdate: async () => ({ outcome, summary: outcome }) })
      await runOuroCli(["update"], deps)
      expect(versions.v2).toBe("new")
      expect(exitCodes).toEqual([])
    }
  })

  it.each<[string, () => Promise<{ outcome: "updated" | "unreachable" | "install-timed-out"; summary: string }>, string]>([
    ["and updates", async () => ({ outcome: "updated", summary: "updated" }), "latest"],
    ["and keeps it when no release source answers", async () => ({ outcome: "unreachable", summary: "offline" }), "pinned"],
    ["and keeps it when all installs time out", async () => ({ outcome: "install-timed-out", summary: "install timed out" }), "pinned"],
    ["and keeps it when the update breaks", async () => { throw new Error("disk full") }, "pinned"],
  ])("ends the wait after a rollback %s", async (_name, second, mode) => {
    let intent: VersionIntent = { schemaVersion: 1, mode: "pinned", targetVersion: "older", pinnedAt: "2999-01-01T00:00:00.000Z", reason: "rollback" }
    const { deps } = machine({
      readVersionIntent: () => intent,
      writeVersionIntent: (next) => { intent = next },
      installOuroCommand: () => ({ installed: true, scriptPath: "/tmp/ouro", pathReady: true, shellProfileUpdated: null, repairedOldLauncher: false }),
      runSelfUpdate: async () => intent.mode === "pinned" ? { outcome: "pinned", summary: "pinned" } : second(),
    })
    await runOuroCli(["update"], deps)
    expect(intent.mode).toBe(mode)
  })

  it("reports ouro's failure even when ouro-v2 is missing too", async () => {
    v2Agent()
    const { deps, printed } = machine({ runSelfUpdate: async () => ({ outcome: "unreachable", summary: "offline" }), runV2Command: async () => null })
    await expect(runOuroCli(["update"], deps)).rejects.toMatchObject({ code: "v2-missing" })
    expect(printed[1]).toBe("ouro: not updated: offline")
  })
})
