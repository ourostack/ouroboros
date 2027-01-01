import { describe, expect, it, vi } from "vitest"

// Hoisted mocks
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
    checkSocketAlive: vi.fn().mockResolvedValueOnce(false).mockResolvedValue(true),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => "/tmp/pending.jsonl"),
    ...overrides,
  }
}

function successfulLauncherInstall() {
  return {
    installed: true,
    scriptPath: "/tmp/.ouro-cli/bin/ouro",
    pathReady: true,
    shellProfileUpdated: null,
    repairedOldLauncher: false,
  }
}

describe("ouro rollback: parsing", () => {
  it("parses 'rollback' with no version", () => {
    expect(parseOuroCommand(["rollback"])).toEqual({ kind: "rollback" })
  })

  it("parses 'rollback' with a specific version", () => {
    expect(parseOuroCommand(["rollback", "0.1.0-alpha.74"])).toEqual({
      kind: "rollback",
      version: "0.1.0-alpha.74",
    })
    expect(parseOuroCommand(["rollback", "v2-alpha.70"])).toEqual({ kind: "rollback", version: "v2-alpha.70" })
  })

  it.each([[["latest"]], [["0.1.0-alpha.74", "v2-alpha.70"]], [["--froce"]]])("refuses %j", (words) => {
    expect(() => parseOuroCommand(["rollback", ...words])).toThrow("Usage: ouro rollback [<version> | v2] [--force]")
  })
})

describe("ouro rollback: execution", () => {
  it("rolls back to previous version when no version arg", async () => {
    const deps = makeDeps({
      getPreviousCliVersion: vi.fn(() => "0.1.0-alpha.79"),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      writeVersionIntent: vi.fn(),
      installOuroCommand: vi.fn(successfulLauncherInstall),
      activateCliVersion: vi.fn(),
      sendCommand: vi.fn(async () => ({ ok: true, message: "stopped" })),
      now: () => Date.parse("2026-10-11T00:00:00.000Z"),
    })

    const result = await runOuroCli(["rollback"], deps)

    expect(deps.activateCliVersion).toHaveBeenCalledWith("0.1.0-alpha.79")
    expect(deps.writeVersionIntent).toHaveBeenCalledWith({
      schemaVersion: 1,
      mode: "pinned",
      targetVersion: "0.1.0-alpha.79",
      pinnedAt: "2026-10-11T00:00:00.000Z",
      reason: "rollback",
    })
    expect(vi.mocked(deps.writeVersionIntent!).mock.invocationCallOrder[0]).toBeLessThan(
      vi.mocked(deps.activateCliVersion!).mock.invocationCallOrder[0],
    )
    expect(deps.sendCommand).toHaveBeenCalledWith("/tmp/ouro-test.sock", { kind: "daemon.stop" })
    expect(result).toContain("rolled back to 0.1.0-alpha.79")
    expect(result).toContain("was 0.1.0-alpha.80")
  })

  it("outputs error when no previous version exists", async () => {
    const deps = makeDeps({
      getPreviousCliVersion: vi.fn(() => null),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      activateCliVersion: vi.fn(),
      setExitCode: vi.fn(),
    })

    const result = await runOuroCli(["rollback"], deps)

    expect(deps.activateCliVersion).not.toHaveBeenCalled()
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
    expect(result).toContain("no previous version")
  })

  it("installs and activates a specific version when not already cached", async () => {
    const deps = makeDeps({
      listCliVersions: vi.fn(() => ["0.1.0-alpha.79", "0.1.0-alpha.80"]),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      installCliVersion: vi.fn(async () => {}),
      activateCliVersion: vi.fn(),
      sendCommand: vi.fn(async () => ({ ok: true, message: "stopped" })),
    })

    const result = await runOuroCli(["rollback", "0.1.0-alpha.74"], deps)

    expect(deps.installCliVersion).toHaveBeenCalledWith("0.1.0-alpha.74")
    expect(deps.activateCliVersion).toHaveBeenCalledWith("0.1.0-alpha.74")
    expect(result).toContain("rolled back to 0.1.0-alpha.74")
  })

  it("downloads the previous version again when a waiting update took its place", async () => {
    const deps = makeDeps({
      getPreviousCliVersion: vi.fn(() => "0.1.0-alpha.79"),
      listCliVersions: vi.fn(() => ["0.1.0-alpha.80", "0.1.0-alpha.81"]),
      installCliVersion: vi.fn(async () => {}),
      activateCliVersion: vi.fn(),
      sendCommand: vi.fn(async () => ({ ok: true, message: "stopped" })),
    })

    await runOuroCli(["rollback"], deps)

    expect(deps.installCliVersion).toHaveBeenCalledWith("0.1.0-alpha.79")
    expect(deps.activateCliVersion).toHaveBeenCalledWith("0.1.0-alpha.79")
  })

  it("skips install when specific version is already cached", async () => {
    const deps = makeDeps({
      listCliVersions: vi.fn(() => ["0.1.0-alpha.74", "0.1.0-alpha.80"]),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      installCliVersion: vi.fn(async () => {}),
      activateCliVersion: vi.fn(),
      sendCommand: vi.fn(async () => ({ ok: true, message: "stopped" })),
    })

    const result = await runOuroCli(["rollback", "0.1.0-alpha.74"], deps)

    expect(deps.installCliVersion).not.toHaveBeenCalled()
    expect(deps.activateCliVersion).toHaveBeenCalledWith("0.1.0-alpha.74")
    expect(result).toContain("rolled back to 0.1.0-alpha.74")
  })

  it("refuses to roll back to a previous version that fails the activation guard", async () => {
    const deps = makeDeps({
      getPreviousCliVersion: vi.fn(() => "0.1.0-alpha.79"),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      validateCliVersionForActivation: vi.fn(() => ({
        ok: false,
        message: "installed runtime 0.1.0-alpha.79 contains blocked package assets",
      })),
      activateCliVersion: vi.fn(),
      sendCommand: vi.fn(async () => ({ ok: true, message: "stopped" })),
      setExitCode: vi.fn(),
    })

    const result = await runOuroCli(["rollback"], deps)

    expect(deps.validateCliVersionForActivation).toHaveBeenCalledWith("0.1.0-alpha.79")
    expect(deps.activateCliVersion).not.toHaveBeenCalled()
    expect(deps.sendCommand).not.toHaveBeenCalled()
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
    expect(result).toContain("refusing to roll back to 0.1.0-alpha.79")
    expect(result).toContain("blocked package assets")
  })

  it("validates a specific rollback target after installing it and before activation", async () => {
    const deps = makeDeps({
      listCliVersions: vi.fn(() => ["0.1.0-alpha.80"]),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      installCliVersion: vi.fn(async () => {}),
      validateCliVersionForActivation: vi.fn(() => ({
        ok: false,
        message: "installed runtime 0.1.0-alpha.74 contains blocked package assets",
      })),
      activateCliVersion: vi.fn(),
      sendCommand: vi.fn(async () => ({ ok: true, message: "stopped" })),
      setExitCode: vi.fn(),
    })

    const result = await runOuroCli(["rollback", "0.1.0-alpha.74"], deps)

    expect(deps.installCliVersion).toHaveBeenCalledWith("0.1.0-alpha.74")
    expect(deps.validateCliVersionForActivation).toHaveBeenCalledWith("0.1.0-alpha.74")
    expect(deps.activateCliVersion).not.toHaveBeenCalled()
    expect(deps.sendCommand).not.toHaveBeenCalled()
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
    expect(result).toContain("refusing to roll back to 0.1.0-alpha.74")
  })

  it("outputs error when install of specific version fails", async () => {
    const deps = makeDeps({
      listCliVersions: vi.fn(() => []),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      installCliVersion: vi.fn(async () => { throw new Error("npm install failed") }),
      activateCliVersion: vi.fn(),
      setExitCode: vi.fn(),
    })

    const result = await runOuroCli(["rollback", "0.1.0-alpha.74"], deps)

    expect(deps.activateCliVersion).not.toHaveBeenCalled()
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
    expect(result).toContain("npm install failed")
  })

  it("does not activate when pinned intent cannot be committed", async () => {
    const deps = makeDeps({
      getPreviousCliVersion: vi.fn(() => "0.1.0-alpha.79"),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      installOuroCommand: vi.fn(successfulLauncherInstall),
      writeVersionIntent: vi.fn(() => { throw new Error("intent disk full") }),
      activateCliVersion: vi.fn(),
    })

    expect(await runOuroCli(["rollback"], deps)).toBe("ouro: not rolled back: intent disk full")
    expect(deps.activateCliVersion).not.toHaveBeenCalled()
  })

  it("does not commit or activate rollback intent when recovery launcher verification fails", async () => {
    const writeVersionIntent = vi.fn()
    const activateCliVersion = vi.fn()
    const deps = makeDeps({
      getPreviousCliVersion: vi.fn(() => "0.1.0-alpha.79"),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      installOuroCommand: vi.fn(() => ({
        installed: false,
        scriptPath: null,
        pathReady: false,
        shellProfileUpdated: null,
        skippedReason: "permission denied",
        repairedOldLauncher: false,
      })),
      writeVersionIntent,
      activateCliVersion,
    })

    expect(await runOuroCli(["rollback"], deps)).toBe(
      "ouro: not rolled back: cannot change Ouro version intent without a verified recovery launcher: permission denied",
    )
    expect(writeVersionIntent).not.toHaveBeenCalled()
    expect(activateCliVersion).not.toHaveBeenCalled()
  })

  it.each([
    ["the installer is unavailable", undefined, "installer unavailable"],
    ["the installer throws an Error", () => { throw new Error("launcher disk failure") }, "launcher disk failure"],
    ["the installer throws a non-Error", () => { throw "launcher exploded" }, "launcher exploded"],
    [
      "the installer cannot verify an unspecified failure",
      () => ({
        installed: false,
        scriptPath: null,
        pathReady: false,
        shellProfileUpdated: null,
        repairedOldLauncher: false,
      }),
      "installation was not verified",
    ],
  ] as const)("keeps rollback intent unchanged when %s", async (_label, installOuroCommand, detail) => {
    const writeVersionIntent = vi.fn()
    const activateCliVersion = vi.fn()
    const deps = makeDeps({
      getPreviousCliVersion: vi.fn(() => "0.1.0-alpha.79"),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      installOuroCommand,
      writeVersionIntent,
      activateCliVersion,
    })

    expect(await runOuroCli(["rollback"], deps)).toBe(
      `ouro: not rolled back: cannot change Ouro version intent without a verified recovery launcher: ${detail}`,
    )
    expect(writeVersionIntent).not.toHaveBeenCalled()
    expect(activateCliVersion).not.toHaveBeenCalled()
  })

  it("daemon stop failure is non-fatal — rollback still succeeds", async () => {
    const deps = makeDeps({
      getPreviousCliVersion: vi.fn(() => "0.1.0-alpha.79"),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      activateCliVersion: vi.fn(),
      sendCommand: vi.fn(async () => { throw new Error("socket not found") }),
    })

    const result = await runOuroCli(["rollback"], deps)

    // Symlinks should still be flipped
    expect(deps.activateCliVersion).toHaveBeenCalledWith("0.1.0-alpha.79")
    expect(result).toContain("rolled back to 0.1.0-alpha.79")
  })
})
