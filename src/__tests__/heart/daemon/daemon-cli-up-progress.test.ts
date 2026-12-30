import { describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { emitNervesEvent } from "../../../nerves/runtime"
import { commandFailure, installRelease, ReleaseTimeout } from "../../../heart/versioning/release-sources"

// Hoisted mocks
const mocks = vi.hoisted(() => ({
  applyPendingUpdates: vi.fn(async () => ({ updated: [] })),
  registerUpdateHook: vi.fn(),
  pruneStaleEphemeralBundles: vi.fn(() => [] as string[]),
  upProgressStartPhase: vi.fn(),
  upProgressCompletePhase: vi.fn(),
  upProgressFailPhase: vi.fn(),
  upProgressEnd: vi.fn(),
  upProgressRender: vi.fn(() => ""),
  upProgressUpdateDetail: vi.fn(),
  upProgressAnnounceStep: vi.fn(),
  upProgressSetPhasePlan: vi.fn(),
  UpProgressConstructor: vi.fn(),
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

vi.mock("../../../heart/daemon/stale-bundle-prune", () => ({
  pruneStaleEphemeralBundles: (...a: any[]) => mocks.pruneStaleEphemeralBundles(...a),
}))

vi.mock("../../../heart/daemon/startup-tui", () => ({
  defaultIsProcessAlive: vi.fn(() => true),
  pollDaemonStartup: vi.fn(async () => ({ stable: [], degraded: [] })),
}))

const mockRuntimeMetadata = vi.hoisted(() => ({
  getRuntimeMetadata: vi.fn(),
}))

vi.mock("../../../heart/daemon/runtime-metadata", () => ({
  getRuntimeMetadata: (...args: unknown[]) => mockRuntimeMetadata.getRuntimeMetadata(...args),
}))

vi.mock("../../../heart/daemon/up-progress", () => ({
  UpProgress: class MockUpProgress {
    constructor(...args: any[]) {
      mocks.UpProgressConstructor(...args)
    }
    startPhase = mocks.upProgressStartPhase
    completePhase = mocks.upProgressCompletePhase
    failPhase = mocks.upProgressFailPhase
    end = mocks.upProgressEnd
    render = mocks.upProgressRender
    updateDetail = mocks.upProgressUpdateDetail
    announceStep = mocks.upProgressAnnounceStep
    setPhasePlan = mocks.upProgressSetPhasePlan
  },
}))

import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"

const PACKAGE_VERSION = JSON.parse(
  fs.readFileSync(path.join(process.cwd(), "package.json"), "utf-8"),
) as { version: string }

mockRuntimeMetadata.getRuntimeMetadata.mockReturnValue({
  version: PACKAGE_VERSION.version,
  lastUpdated: "2026-04-10T05:02:36.000Z",
  repoRoot: process.cwd(),
  configFingerprint: "test-config-fingerprint",
})

function daemonStatusOk() {
  return {
    ok: true,
    summary: "running",
    data: {
      overview: {
        daemon: "running",
        health: "ok",
        socketPath: "/tmp/ouro-test.sock",
        version: "0.1.0-alpha.20",
        lastUpdated: "2026-03-09T11:00:00.000Z",
        workerCount: 0,
        senseCount: 0,
      },
      senses: [],
      workers: [],
    },
  }
}

function createDeterministicClock(startMs = Date.parse("2026-04-10T05:02:36.000Z")): {
  now: () => number
  sleep: ReturnType<typeof vi.fn>
} {
  let nowMs = startMs
  return {
    now: () => nowMs,
    sleep: vi.fn(async (ms: number) => {
      nowMs += ms
    }),
  }
}

function makeDeps(overrides?: Partial<OuroCliDeps>): OuroCliDeps {
  return {
    socketPath: "/tmp/ouro-test.sock",
    sendCommand: vi.fn(async (_socketPath, command) => {
      if (command.kind === "daemon.status") {
        return daemonStatusOk()
      }
      return { ok: true, summary: "ok" }
    }),
    startDaemonProcess: vi.fn(async () => ({ pid: 123 })),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn().mockResolvedValueOnce(false).mockResolvedValue(true),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => "/tmp/pending.jsonl"),
    // Layer 2: stub the boot sync probe so tests don't hit the real git op
    // path against the developer's home bundles.
    runBootSyncProbeImpl: vi.fn(async () => ({ findings: [], durationMs: 0 })),
    ...createDeterministicClock(),
    ...overrides,
  }
}

describe("ouro up: UpProgress integration", () => {
  it("emits at least one nerves event", () => {
    emitNervesEvent({ component: "daemon", event: "daemon.cli_up_progress_test", message: "testing up progress" })
  })

  it("creates an UpProgress instance during daemon.up", async () => {
    mocks.UpProgressConstructor.mockClear()
    const deps = makeDeps()

    await runOuroCli(["up"], deps)

    expect(mocks.UpProgressConstructor).toHaveBeenCalled()
  })

  it("does not force ouro up progress into non-TTY mode", async () => {
    mocks.UpProgressConstructor.mockClear()
    const deps = makeDeps({
      isTTY: true,
      writeRaw: vi.fn(),
    })

    await runOuroCli(["up"], deps)

    expect(mocks.UpProgressConstructor).toHaveBeenCalledWith(expect.objectContaining({
      isTTY: true,
    }))
  })

  it("lets the shared UpProgress TUI own the tty masthead render path", async () => {
    const writeRaw = vi.fn()
    const deps = makeDeps({
      isTTY: true,
      writeRaw,
    })

    await runOuroCli(["up"], deps)

    expect(writeRaw).not.toHaveBeenCalled()
  })

  it("calls startPhase('update check') before update check", async () => {
    mocks.upProgressStartPhase.mockClear()
    const deps = makeDeps({
      checkForCliUpdate: vi.fn(async () => ({ available: false })),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
    })

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressStartPhase).toHaveBeenCalledWith("update check")
  })

  it("shows a live detail line while checking the registry", async () => {
    mocks.upProgressUpdateDetail.mockClear()
    const deps = makeDeps({
      checkForCliUpdate: vi.fn(async () => ({ available: false })),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
    })

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressUpdateDetail).toHaveBeenCalledWith(
      expect.stringMatching(/^current runtime: .+\nchecking npm registry\ncontinuing startup if it stays quiet$/),
    )
  })

  it("calls completePhase('update check', 'up to date') when no update available", async () => {
    mocks.upProgressCompletePhase.mockClear()
    const deps = makeDeps({
      checkForCliUpdate: vi.fn(async () => ({ available: false })),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
    })

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith("update check", "up to date")
  })

  it("calls completePhase('update check', 'skipped; registry did not answer') when the registry stalls", async () => {
    mocks.upProgressCompletePhase.mockClear()
    const deps = makeDeps({
      checkForCliUpdate: vi.fn(() => new Promise<never>(() => {})),
      updateCheckTimeoutMs: 1,
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
    })

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith(
      "update check",
      "skipped; registry did not answer",
    )
  })

  it("calls completePhase('update check', 'skipped; update check unavailable') when the update check throws", async () => {
    mocks.upProgressCompletePhase.mockClear()
    const deps = makeDeps({
      checkForCliUpdate: vi.fn(async () => { throw new Error("kaboom") }),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
    })

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith(
      "update check",
      "skipped; update check unavailable",
    )
  })

  it.each([
    ["npm error code E404\nnpm error 404 GET https://registry.npmjs.org/@ouro.bot/cli/-/cli-0.1.0-alpha.90.tgz", "skipped; could not install 0.1.0-alpha.90: npm lists it but is not serving it yet, so the next run tries again"],
    ["disk full", "skipped; could not install 0.1.0-alpha.90: disk full"],
  ])("names the install failure in the update check line (%#)", async (said, line) => {
    mocks.upProgressCompletePhase.mockClear()
    const deps = makeDeps({
      checkForCliUpdate: vi.fn(async () => ({ available: true, latestVersion: "0.1.0-alpha.90" })),
      installCliVersion: vi.fn(async () => { throw new Error(said) }),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
    })

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith("update check", line)
  })

  const tarball404 = "npm error code E404\nnpm error 404 GET https://example.test/@ouro.bot/cli/-/cli-0.1.0-alpha.90.tgz\nnpm error 404\nnpm error 404 Not found\nnpm error See log"
  const metadata404 = [
    "npm warn tarball tarball data for other@https://example.test/other/-/other-1.0.0.tgz seems to be corrupted. Trying again.",
    "npm error code E404",
    "npm error 404 Not Found - GET https://example.test/@ouro.bot%2fcli - Not found",
    "npm error 404 '@ouro.bot/cli@0.1.0-alpha.90' is not in this registry.",
    "npm error See log",
  ].join("\n")
  it.each([
    [tarball404, tarball404, "not serving it yet"],
    ["npm error code ETARGET", "npm error code EACCES", "EACCES"],
    ["npm error code ETARGET", metadata404, "npmjs: npm error code E404"],
    ["npm error code ETARGET", tarball404.replace("alpha.90", "alpha.89"), "npmjs: npm install failed: npm error code E404"],
  ])("uses every install source's verdict in the update check line (%#)", async (mirror, direct, expected) => {
    mocks.upProgressCompletePhase.mockClear()
    const cliHome = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-install-"))
    const deps = makeDeps({
      checkForCliUpdate: async () => ({ available: true, latestVersion: "0.1.0-alpha.90" }),
      getCurrentCliVersion: () => "0.1.0-alpha.80",
      installCliVersion: async (version) => {
        await installRelease(version, { latestVersion: version, answers: [] }, cliHome, {
          execFile: async (command, args, { timeoutMs }) => {
            const stderr = args.includes("--registry") ? direct : mirror
            throw new Error(commandFailure(command, args, { message: "Command failed" }, stderr, timeoutMs))
          },
        })
      },
    })

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith("update check", expect.stringContaining(expected))
  })

  const legacyDenied = new Error("npm ERR! code EACCES\nnpm ERR! path /private/example\nnpm ERR! one\nnpm ERR! two\nnpm ERR! three\nnpm ERR! four")
  it.each([
    [new ReleaseTimeout("download deadline"), new Error("npm error code EACCES"), "npm-registry: npm error code EACCES"],
    [new Error("npm error code EACCES"), new ReleaseTimeout("npm deadline"), "shared install: npm error code EACCES"],
    [new ReleaseTimeout("download deadline"), legacyDenied, "npm-registry: npm ERR! code EACCES"],
    [legacyDenied, new ReleaseTimeout("npm deadline"), "shared install: npm ERR! code EACCES"],
    [new ReleaseTimeout("download deadline"), new ReleaseTimeout("npm deadline"), "shared install: download deadline"],
  ] as const)("shows the completed failure before timeouts at startup (%#)", async (shared, npm, expected) => {
    mocks.upProgressCompletePhase.mockClear()
    const cliHome = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-install-"))
    try {
      await runOuroCli(["up"], makeDeps({
        checkForCliUpdate: async () => ({ available: true, latestVersion: "0.1.0-alpha.90" }),
        getCurrentCliVersion: () => "0.1.0-alpha.80",
        installCliVersion: async version => {
          await installRelease(version, { latestVersion: version, answers: [] }, cliHome, {
            fetchJson: async () => ({ dist: { tarball: "https://example.test/cli.tgz", integrity: "sha512-YQ==" } }),
            download: async () => { throw shared },
            execFile: async () => { throw npm },
          })
        },
      }))
      expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith("update check", expect.stringContaining(expected))
    } finally {
      fs.rmSync(cliHome, { recursive: true, force: true })
    }
  })

  it("says the check was incomplete when a source did not answer and the others are older", async () => {
    mocks.upProgressCompletePhase.mockClear()
    const deps = makeDeps({
      checkForCliUpdate: vi.fn(async () => ({ available: false, latestVersion: "0.1.0-alpha.70", unanswered: ["github", "npmjs"] })),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
    })

    await runOuroCli(["up", "--latest"], deps)

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith(
      "update check",
      "check incomplete (kept 0.1.0-alpha.80; github, npmjs did not answer, and the newest release that did, 0.1.0-alpha.70, is older)",
    )
  })

  it("calls completePhase with version when update is installed", async () => {
    mocks.upProgressCompletePhase.mockClear()
    const reExec = vi.fn(() => { throw new Error("__REEXEC__") }) as unknown as (args: string[]) => never
    const deps = makeDeps({
      checkForCliUpdate: vi.fn(async () => ({ available: true, latestVersion: "0.1.0-alpha.90" })),
      installCliVersion: vi.fn(async () => {}),
      activateCliVersion: vi.fn(),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      reExecFromNewVersion: reExec,
    })

    // end() must be called before re-exec
    mocks.upProgressEnd.mockClear()
    await expect(runOuroCli(["up"], deps)).rejects.toThrow("__REEXEC__")

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith(
      "update check",
      expect.stringContaining("0.1.0-alpha.90"),
    )
    expect(mocks.upProgressEnd).toHaveBeenCalled()
  })

  it("calls startPhase('system setup') for system setup phase", async () => {
    mocks.upProgressStartPhase.mockClear()
    const deps = makeDeps()

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressStartPhase).toHaveBeenCalledWith("system setup")
  })

  it("calls completePhase('system setup') after system setup", async () => {
    mocks.upProgressCompletePhase.mockClear()
    const deps = makeDeps()

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith("system setup")
  })

  it("calls startPhase('starting daemon') for daemon start", async () => {
    mocks.upProgressStartPhase.mockClear()
    const deps = makeDeps()

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressStartPhase).toHaveBeenCalledWith("starting daemon")
  })

  it("completes starting daemon explicitly before provider checks", async () => {
    mocks.upProgressStartPhase.mockClear()
    mocks.upProgressCompletePhase.mockClear()
    const deps = makeDeps({
      checkSocketAlive: vi.fn().mockResolvedValueOnce(true).mockResolvedValue(true),
      sendCommand: vi.fn(async (_socketPath, command) => {
        if (command.kind === "daemon.status") {
          return {
            ok: true,
            summary: "running",
            data: {
              overview: {
                daemon: "running",
                health: "ok",
                socketPath: "/tmp/ouro-test.sock",
                version: "0.1.0-alpha.20",
                lastUpdated: "2026-03-09T11:00:00.000Z",
                workerCount: 0,
                senseCount: 0,
              },
              senses: [],
              workers: [],
            },
          }
        }
        return { ok: true, summary: "ok" }
      }),
    })

    await runOuroCli(["up"], deps)

    const completeDaemonIndex = mocks.upProgressCompletePhase.mock.calls.findIndex(
      (call: unknown[]) => call[0] === "starting daemon",
    )
    const startProviderIndex = mocks.upProgressStartPhase.mock.calls.findIndex(
      (call: unknown[]) => call[0] === "provider checks",
    )
    expect(completeDaemonIndex).toBeGreaterThanOrEqual(0)
    expect(startProviderIndex).toBeGreaterThanOrEqual(0)
    expect(mocks.upProgressCompletePhase.mock.invocationCallOrder[completeDaemonIndex]).toBeLessThan(
      mocks.upProgressStartPhase.mock.invocationCallOrder[startProviderIndex]!,
    )
  })

  it("does not hand off when the daemon answers with degraded runtime health", async () => {
    const deps = makeDeps({
      finalDaemonHealthSettleTimeoutMs: 0,
      checkSocketAlive: vi.fn().mockResolvedValueOnce(true).mockResolvedValue(true),
      sendCommand: vi.fn(async (_socketPath, command) => {
        if (command.kind === "daemon.status") {
          return {
            ok: true,
            summary: "running",
            data: {
              overview: {
                daemon: "running",
                health: "warn",
                socketPath: "/tmp/ouro-test.sock",
                version: "0.1.0-alpha.20",
                lastUpdated: "2026-03-09T11:00:00.000Z",
                workerCount: 0,
                senseCount: 1,
              },
              senses: [
                {
                  agent: "slugger",
                  sense: "bluebubbles",
                  enabled: true,
                  status: "error",
                  detail: "listener unreachable",
                },
              ],
              workers: [],
            },
          }
        }
        return { ok: true, summary: "ok" }
      }),
    })

    const setExitCode = vi.fn()
    const result = await runOuroCli(["up"], { ...deps, setExitCode })

    expect(result).toContain("background service stopped before boot finished")
    expect(result).toContain("runtime health is warn")
    expect(result).toContain("slugger/bluebubbles: error - listener unreachable")
    // The self-updater reads this exit code as "came up, but health blocked handoff".
    expect(setExitCode).toHaveBeenCalledWith(3)
  })

  it("keeps exit code 1 when the final check fails for any reason other than health", async () => {
    const deps = makeDeps({
      finalDaemonHealthSettleTimeoutMs: 0,
      checkSocketAlive: vi.fn().mockResolvedValue(true),
      sendCommand: vi.fn(async (_socketPath, command) => {
        if (command.kind === "daemon.status") {
          return {
            ok: true,
            summary: "stopping",
            data: {
              overview: {
                daemon: "stopping",
                health: "ok",
                socketPath: "/tmp/ouro-test.sock",
                version: "0.1.0-alpha.20",
                lastUpdated: "2026-03-09T11:00:00.000Z",
                workerCount: 0,
                senseCount: 0,
              },
              senses: [],
              workers: [],
            },
          }
        }
        return { ok: true, summary: "ok" }
      }),
    })

    const setExitCode = vi.fn()
    const result = await runOuroCli(["up"], { ...deps, setExitCode })

    expect(result).toContain("the daemon reported state stopping")
    expect(setExitCode).toHaveBeenCalledWith(1)
    expect(setExitCode).not.toHaveBeenCalledWith(3)
  })

  it("hands off when runtime health only has advisory health warnings", async () => {
    mocks.upProgressCompletePhase.mockClear()
    const deps = makeDeps({
      checkSocketAlive: vi.fn().mockResolvedValueOnce(true).mockResolvedValue(true),
      sendCommand: vi.fn(async (_socketPath, command) => {
        if (command.kind === "daemon.status") {
          return {
            ok: true,
            summary: "running",
            data: {
              overview: {
                daemon: "running",
                health: "warn",
                socketPath: "/tmp/ouro-test.sock",
                version: "0.1.0-alpha.20",
                lastUpdated: "2026-03-09T11:00:00.000Z",
                workerCount: 2,
                senseCount: 1,
              },
              senses: [
                {
                  agent: "slugger",
                  sense: "bluebubbles",
                  enabled: true,
                  status: "running",
                  detail: ":18790 /bluebubbles-webhook",
                },
              ],
              workers: [
                {
                  agent: "slugger",
                  worker: "private-runtime",
                  autoStart: true,
                  status: "running",
                  pid: 123,
                  restartCount: 0,
                  startedAt: "2026-03-09T11:00:00.000Z",
                  lastExitCode: null,
                  lastSignal: null,
                  errorReason: null,
                  fixHint: null,
                },
                {
                  agent: "slugger",
                  worker: "parked-runtime",
                  autoStart: false,
                  status: "stopped",
                  pid: null,
                  restartCount: 0,
                  startedAt: null,
                  lastExitCode: null,
                  lastSignal: null,
                  errorReason: null,
                  fixHint: null,
                },
              ],
              healthChecks: [
                {
                  name: "disk-space",
                  status: "ok",
                  message: "disk usage healthy (10%)",
                },
                {
                  name: "context-loss-sentinel:slugger",
                  status: "warn",
                  message: "Sentinel watch: deterministic recovery can continue, but one or more signals need attention",
                },
              ],
            },
          }
        }
        return { ok: true, summary: "ok" }
      }),
    })

    const result = await runOuroCli(["up"], deps)

    expect(result).not.toContain("background service stopped before boot finished")
    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith(
      "final daemon check",
      "daemon answered with advisory health warnings",
    )
  })

  it("does not hand off when runtime health includes a blocking health check warning", async () => {
    const deps = makeDeps({
      finalDaemonHealthSettleTimeoutMs: 0,
      checkSocketAlive: vi.fn().mockResolvedValueOnce(true).mockResolvedValue(true),
      sendCommand: vi.fn(async (_socketPath, command) => {
        if (command.kind === "daemon.status") {
          return {
            ok: true,
            summary: "running",
            data: {
              overview: {
                daemon: "running",
                health: "warn",
                socketPath: "/tmp/ouro-test.sock",
                version: "0.1.0-alpha.20",
                lastUpdated: "2026-03-09T11:00:00.000Z",
                workerCount: 0,
                senseCount: 1,
              },
              senses: [
                {
                  agent: "slugger",
                  sense: "bluebubbles",
                  enabled: true,
                  status: "running",
                  detail: ":18790 /bluebubbles-webhook",
                },
              ],
              workers: [],
              healthChecks: [
                {
                  name: "cron-health",
                  status: "warn",
                  message: "cron jobs degraded; timer fallback active: slugger:rsvp-wedding:cadence",
                },
                {
                  name: "context-loss-sentinel:slugger",
                  status: "critical",
                  message: "Sentinel blocked: provider:outward live check failed",
                },
              ],
            },
          }
        }
        return { ok: true, summary: "ok" }
      }),
    })

    const result = await runOuroCli(["up"], deps)

    expect(result).toContain("background service stopped before boot finished")
    expect(result).toContain(
      "cron-health: warn - cron jobs degraded; timer fallback active: slugger:rsvp-wedding:cadence",
    )
    expect(result).toContain(
      "context-loss-sentinel:slugger: critical - Sentinel blocked: provider:outward live check failed",
    )
  })

  it("does not hand off when runtime health is degraded by a worker row before health checks populate", async () => {
    const deps = makeDeps({
      finalDaemonHealthSettleTimeoutMs: 0,
      checkSocketAlive: vi.fn().mockResolvedValueOnce(true).mockResolvedValue(true),
      sendCommand: vi.fn(async (_socketPath, command) => {
        if (command.kind === "daemon.status") {
          return {
            ok: true,
            summary: "running",
            data: {
              overview: {
                daemon: "running",
                health: "warn",
                socketPath: "/tmp/ouro-test.sock",
                version: "0.1.0-alpha.20",
                lastUpdated: "2026-03-09T11:00:00.000Z",
                workerCount: 2,
                senseCount: 1,
              },
              senses: [
                {
                  agent: "slugger",
                  sense: "bluebubbles",
                  enabled: true,
                  status: "running",
                  detail: ":18790 /bluebubbles-webhook",
                },
              ],
              workers: [
                {
                  agent: "slugger",
                  worker: "private-runtime",
                  autoStart: true,
                  status: "starting",
                  pid: 123,
                  restartCount: 0,
                  startedAt: "2026-03-09T11:00:00.000Z",
                  lastExitCode: null,
                  lastSignal: null,
                  errorReason: "booting",
                  fixHint: "wait for startup",
                },
                {
                  agent: "ouroboros",
                  worker: "private-runtime",
                  autoStart: true,
                  status: "starting",
                  pid: 456,
                  restartCount: 0,
                  startedAt: "2026-03-09T11:00:00.000Z",
                  lastExitCode: null,
                  lastSignal: null,
                  errorReason: null,
                  fixHint: null,
                },
              ],
              healthChecks: [],
            },
          }
        }
        return { ok: true, summary: "ok" }
      }),
    })

    const result = await runOuroCli(["up"], deps)

    expect(result).toContain("background service stopped before boot finished")
    expect(result).toContain("slugger/private-runtime: starting - booting; fix: wait for startup")
    expect(result).toContain("ouroboros/private-runtime: starting")
  })

  it("waits for transient degraded runtime health before handing off", async () => {
    mocks.upProgressUpdateDetail.mockClear()
    mocks.upProgressCompletePhase.mockClear()
    let now = 0
    let statusCalls = 0
    const sleep = vi.fn(async (ms: number) => {
      now += ms
    })
    const deps = makeDeps({
      now: () => now,
      sleep,
      finalDaemonHealthSettleTimeoutMs: 1_000,
      finalDaemonHealthSettlePollIntervalMs: 100,
      checkSocketAlive: vi.fn().mockResolvedValue(true),
      sendCommand: vi.fn(async (_socketPath, command) => {
        if (command.kind === "daemon.status") {
          statusCalls += 1
          if (statusCalls === 2) {
            return {
              ok: true,
              summary: "running",
              data: {
                overview: {
                  daemon: "running",
                  health: "warn",
                  socketPath: "/tmp/ouro-test.sock",
                  version: "0.1.0-alpha.20",
                  lastUpdated: "2026-03-09T11:00:00.000Z",
                  workerCount: 0,
                  senseCount: 1,
                },
                senses: [
                  {
                    agent: "slugger",
                    sense: "bluebubbles",
                    enabled: true,
                    status: "error",
                    detail: "listener still starting",
                  },
                ],
                workers: [],
              },
            }
          }
          return daemonStatusOk()
        }
        return { ok: true, summary: "ok" }
      }),
    })

    const result = await runOuroCli(["up"], deps)

    expect(result).not.toContain("background service stopped before boot finished")
    expect(sleep).toHaveBeenCalledWith(100)
    expect(mocks.upProgressUpdateDetail).toHaveBeenCalledWith(
      "runtime health is warn; slugger/bluebubbles: error - listener still starting\nwaiting for enabled senses to prove healthy",
    )
    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith("final daemon check", "daemon answered")
  })

  it("waits for a transient final socket miss before handing off", async () => {
    mocks.upProgressStartPhase.mockClear()
    mocks.upProgressUpdateDetail.mockClear()
    mocks.upProgressCompletePhase.mockClear()
    let now = 0
    let finalPhaseStarted = false
    let finalSocketChecks = 0
    const sleep = vi.fn(async (ms: number) => {
      now += ms
    })
    mocks.upProgressStartPhase.mockImplementation((phase: string) => {
      if (phase === "final daemon check") finalPhaseStarted = true
    })
    const checkSocketAlive = vi.fn(async () => {
      if (!finalPhaseStarted) return true
      finalSocketChecks += 1
      return finalSocketChecks > 1
    })
    const deps = makeDeps({
      now: () => now,
      sleep,
      finalDaemonHealthSettleTimeoutMs: 1_000,
      finalDaemonHealthSettlePollIntervalMs: 100,
      checkSocketAlive,
      sendCommand: vi.fn(async (_socketPath, command) => {
        if (command.kind === "daemon.status") return daemonStatusOk()
        return { ok: true, summary: "ok" }
      }),
    })

    let result = ""
    try {
      result = await runOuroCli(["up"], deps)
    } finally {
      mocks.upProgressStartPhase.mockReset()
    }

    expect(result).not.toContain("background service stopped before boot finished")
    expect(checkSocketAlive).toHaveBeenCalledWith("/tmp/ouro-test.sock")
    expect(checkSocketAlive.mock.calls.length).toBeGreaterThanOrEqual(3)
    expect(finalSocketChecks).toBe(2)
    expect(sleep).toHaveBeenCalled()
    expect(mocks.upProgressUpdateDetail).toHaveBeenCalledWith(
      "the daemon socket is no longer answering\nwaiting for enabled senses to prove healthy",
    )
    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith("final daemon check", "daemon answered")
  })

  it("waits through a full periodic health cycle by default before failing final handoff", async () => {
    mocks.upProgressCompletePhase.mockClear()
    let now = 0
    const sleep = vi.fn(async (ms: number) => {
      now += ms
    })
    const deps = makeDeps({
      now: () => now,
      sleep,
      finalDaemonHealthSettlePollIntervalMs: 10_000,
      checkSocketAlive: vi.fn().mockResolvedValue(true),
      sendCommand: vi.fn(async (_socketPath, command) => {
        if (command.kind === "daemon.status") {
          if (now < 65_000) {
            return {
              ok: true,
              summary: "running",
              data: {
                overview: {
                  daemon: "running",
                  health: "warn",
                  socketPath: "/tmp/ouro-test.sock",
                  version: "0.1.0-alpha.20",
                  lastUpdated: "2026-03-09T11:00:00.000Z",
                  workerCount: 0,
                  senseCount: 1,
                },
                senses: [
                  {
                    agent: "slugger",
                    sense: "voice",
                    enabled: true,
                    status: "error",
                    detail: "canary has not completed the next health cycle",
                  },
                ],
                workers: [],
              },
            }
          }
          return daemonStatusOk()
        }
        return { ok: true, summary: "ok" }
      }),
    })

    const result = await runOuroCli(["up"], deps)

    expect(result).not.toContain("background service stopped before boot finished")
    expect(sleep).toHaveBeenCalledWith(10_000)
    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith("final daemon check", "daemon answered")
  })

  it("reports the last degraded runtime health after the settle window expires", async () => {
    let now = 0
    let statusCalls = 0
    const deps = makeDeps({
      now: () => now,
      sleep: vi.fn(async (ms: number) => {
        now += ms
      }),
      finalDaemonHealthSettleTimeoutMs: 1_000,
      finalDaemonHealthSettlePollIntervalMs: 1_000,
      checkSocketAlive: vi.fn().mockResolvedValue(true),
      sendCommand: vi.fn(async (_socketPath, command) => {
        if (command.kind === "daemon.status") {
          statusCalls += 1
          if (statusCalls === 1) return daemonStatusOk()
          return {
            ok: true,
            summary: "running",
            data: {
              overview: {
                daemon: "running",
                health: "warn",
                socketPath: "/tmp/ouro-test.sock",
                version: "0.1.0-alpha.20",
                lastUpdated: "2026-03-09T11:00:00.000Z",
                workerCount: 0,
                senseCount: 1,
              },
              senses: [
                {
                  agent: "slugger",
                  sense: "mail",
                  enabled: true,
                  status: "needs_config",
                  detail: "missing vault runtime/config (slugger)",
                },
              ],
              workers: [],
            },
          }
        }
        return { ok: true, summary: "ok" }
      }),
    })

    const result = await runOuroCli(["up"], deps)

    expect(result).toContain("background service stopped before boot finished")
    expect(result).toContain("runtime health is warn; slugger/mail: needs_config - missing vault runtime/config (slugger) after waiting 1s")
  })

  it("keeps daemon startup unresolved and surfaces replacement breadcrumbs when a drift restart does not answer", async () => {
    vi.useFakeTimers()
    mocks.upProgressCompletePhase.mockClear()
    mocks.upProgressFailPhase.mockClear()
    mocks.upProgressEnd.mockClear()
    mocks.upProgressAnnounceStep.mockClear()
    const sendCommand = vi.fn(async (_socketPath, command) => {
      if (command.kind === "daemon.status") {
        return {
          ok: true,
          summary: "running",
          data: {
            overview: {
              daemon: "running",
              health: "ok",
              socketPath: "/tmp/ouro-test.sock",
              version: "0.1.0-alpha.1",
              lastUpdated: "2026-03-09T11:00:00.000Z",
              workerCount: 0,
              senseCount: 0,
            },
            senses: [],
            workers: [],
          },
        }
      }
      return { ok: true, summary: "ok" }
    })
    const checkSocketAlive = vi.fn().mockResolvedValueOnce(true).mockResolvedValue(false)
    const deps = makeDeps({
      sendCommand,
      checkSocketAlive,
      startDaemonProcess: vi.fn(async () => ({ pid: 456 })),
      cleanupStaleSocket: vi.fn(),
      now: undefined,
      sleep: undefined,
      startupPollIntervalMs: 1,
      startupTimeoutMs: 10,
    })

    try {
      const resultPromise = runOuroCli(["up"], deps)
      await vi.advanceTimersByTimeAsync(50)
      const result = await resultPromise

      expect(result).toContain("did not finish booting")
      expect(result).toContain("did not answer within 1s")
      expect(mocks.upProgressCompletePhase).not.toHaveBeenCalledWith("starting daemon", expect.anything())
      expect(mocks.upProgressFailPhase).toHaveBeenCalledWith(
        "starting daemon",
        expect.stringContaining("did not answer"),
      )
      expect(mocks.upProgressAnnounceStep.mock.calls.some(
        (call: unknown[]) => String(call[0]).includes("background service"),
      )).toBe(true)
      expect(mocks.upProgressEnd).toHaveBeenCalled()
      expect(deps.writeStdout).toHaveBeenCalledWith(result)
    } finally {
      vi.useRealTimers()
    }
  })

  it("stops waiting when a fresh daemon exits before opening its socket", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-startup-exit-"))
    const logDir = path.join(bundlesRoot, "slugger.ouro", "state", "daemon", "logs")
    fs.mkdirSync(logDir, { recursive: true })
    fs.writeFileSync(
      path.join(logDir, "daemon.ndjson"),
      `${JSON.stringify({ message: "hostile stale provider response" })}\n`,
    )
    const deps = makeDeps({
      bundlesRoot,
      checkSocketAlive: vi.fn(async () => false),
      startDaemonProcess: vi.fn(async () => ({ pid: 456 })),
      isProcessAlive: vi.fn(() => false),
      now: vi.fn(() => 2_000),
      readDaemonStartupTombstone: vi.fn(() => ({
        reason: "startupFailure",
        message: "stale tombstone response",
        timestamp: new Date(1_999).toISOString(),
        pid: 456,
      })),
      startupPollIntervalMs: 1,
      startupTimeoutMs: 60_000,
      readRecentDaemonLogLines: vi.fn(() => ["hostile stale provider response"]),
    })

    try {
      const result = await runOuroCli(["up"], deps)

      expect(result).toContain("did not finish booting")
      expect(result).toContain("exited before answering")
      expect(result).not.toContain("hostile stale provider response")
      expect(result).not.toContain("stale tombstone response")
      expect(deps.isProcessAlive).toHaveBeenCalledWith(456)
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("surfaces a fresh PID-matched startup tombstone before polling the socket", async () => {
    const deps = makeDeps({
      healthFilePath: "/tmp/daemon-health.json",
      readHealthState: vi.fn(() => null),
      readHealthUpdatedAt: vi.fn(() => null),
      checkSocketAlive: vi.fn(async () => false),
      startDaemonProcess: vi.fn(async () => ({ pid: 456 })),
      isProcessAlive: vi.fn(() => true),
      now: vi.fn(() => 2_000),
      sleep: vi.fn(async () => undefined),
      readDaemonStartupTombstone: vi.fn(() => ({
        reason: "startupFailurePublic",
        message: "Provider checks need attention\nslugger: outward provider minimax / MiniMax-M2.5 failed live check",
        timestamp: new Date(2_000).toISOString(),
        pid: 456,
      })),
      readRecentDaemonLogLines: vi.fn(() => ["secret-bearing raw daemon log"]),
    })

    const result = await runOuroCli(["up"], deps)

    expect(result).toContain("Provider checks need attention")
    expect(result).toContain("failed live check")
    expect(result).not.toContain("secret-bearing raw daemon log")
    expect(deps.isProcessAlive).not.toHaveBeenCalled()
  })

  it("stops a health-monitored startup when the fresh daemon process exits", async () => {
    const deps = makeDeps({
      healthFilePath: "/tmp/daemon-health.json",
      readHealthState: vi.fn(() => null),
      readHealthUpdatedAt: vi.fn(() => null),
      checkSocketAlive: vi.fn(async () => false),
      startDaemonProcess: vi.fn(async () => ({ pid: 456 })),
      isProcessAlive: vi.fn(() => false),
      sleep: vi.fn(async () => undefined),
      readDaemonStartupTombstone: vi.fn(() => null),
    })

    const result = await runOuroCli(["up"], deps)

    expect(result).toContain("new background service exited before answering")
    expect(deps.isProcessAlive).toHaveBeenCalledWith(456)
  })

  it("accepts a fresh startup tombstone when launchd does not return a PID", async () => {
    const deps = makeDeps({
      checkSocketAlive: vi.fn(async () => false),
      startDaemonProcess: vi.fn(async () => ({ pid: null })),
      now: vi.fn(() => 2_000),
      sleep: vi.fn(async () => undefined),
      readDaemonStartupTombstone: vi.fn(() => ({
        reason: "startupFailurePublic",
        message: "Provider checks need attention",
        timestamp: new Date(2_000).toISOString(),
        pid: 999,
      })),
    })

    const result = await runOuroCli(["up"], deps)

    expect(result).toContain("Provider checks need attention")
  })

  it.each([
    ["stale", { reason: "startupFailurePublic", message: "stale failure", timestamp: new Date(1_999).toISOString(), pid: 456 }],
    ["PID-mismatched", { reason: "startupFailurePublic", message: "wrong process", timestamp: new Date(2_000).toISOString(), pid: 999 }],
    ["wrong-reason", { reason: "sigterm", message: "old shutdown", timestamp: new Date(2_000).toISOString(), pid: 456 }],
  ])("ignores a %s startup tombstone", async (_label, tombstone) => {
    const checkSocketAlive = vi.fn().mockResolvedValueOnce(false).mockResolvedValue(true)
    const deps = makeDeps({
      checkSocketAlive,
      startDaemonProcess: vi.fn(async () => ({ pid: 456 })),
      now: vi.fn(() => 2_000),
      sleep: vi.fn(async () => undefined),
      readDaemonStartupTombstone: vi.fn(() => tombstone),
    })

    const result = await runOuroCli(["up"], deps)

    expect(result).not.toContain("did not finish booting")
    expect(result).not.toContain(tombstone.message)
  })

  it("redacts a fresh raw startup failure when launchd does not return a PID", async () => {
    const deps = makeDeps({
      checkSocketAlive: vi.fn(async () => false),
      startDaemonProcess: vi.fn(async () => ({ pid: null })),
      now: vi.fn(() => 2_000),
      sleep: vi.fn(async () => undefined),
      readDaemonStartupTombstone: vi.fn(() => ({
        reason: "startupFailure",
        message: "raw secret-bearing daemon rejection",
        timestamp: new Date(2_000).toISOString(),
        pid: 999,
      })),
      readRecentDaemonLogLines: vi.fn(() => ["raw secret-bearing daemon log"]),
    })

    const result = await runOuroCli(["up"], deps)

    expect(result).toContain("background service failed during startup")
    expect(result).toContain("ouro doctor")
    expect(result).not.toContain("raw secret-bearing daemon rejection")
    expect(result).not.toContain("raw secret-bearing daemon log")
  })

  it("uses plain-English replacement breadcrumbs while swapping in a new daemon", async () => {
    mocks.upProgressAnnounceStep.mockClear()
    const sendCommand = vi.fn(async (_socketPath, command) => {
      if (command.kind === "daemon.status") {
        return {
          ok: true,
          summary: "running",
          data: {
            overview: {
              daemon: "running",
              health: "ok",
              socketPath: "/tmp/ouro-test.sock",
              version: "0.1.0-alpha.1",
              lastUpdated: "2026-03-09T11:00:00.000Z",
              workerCount: 0,
              senseCount: 0,
            },
            senses: [],
            workers: [],
          },
        }
      }
      return { ok: true, summary: "ok" }
    })
    const deps = makeDeps({
      sendCommand,
      checkSocketAlive: vi.fn(async () => true),
      startDaemonProcess: vi.fn(async () => ({ pid: 456 })),
      cleanupStaleSocket: vi.fn(),
    })

    await runOuroCli(["up"], deps)

    const announced = mocks.upProgressAnnounceStep.mock.calls.map((call: unknown[]) => String(call[0]))
    expect(announced).toContain("checking whether an older background service is already running")
    expect(announced).toContain("stopping the older background service")
    expect(announced).toContain("starting the replacement background service")
    expect(announced.some((line: string) => line.includes("replacement background service"))).toBe(true)
  })

  it("calls end() before pollDaemonStartup takes over", async () => {
    mocks.upProgressEnd.mockClear()
    const deps = makeDeps()

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressEnd).toHaveBeenCalled()
  })

  it("calls end() before re-exec", async () => {
    mocks.upProgressEnd.mockClear()
    const endCallOrder: string[] = []
    mocks.upProgressEnd.mockImplementation(() => endCallOrder.push("end"))
    const reExec = vi.fn(() => {
      endCallOrder.push("reexec")
      throw new Error("__REEXEC__")
    }) as unknown as (args: string[]) => never
    const deps = makeDeps({
      checkForCliUpdate: vi.fn(async () => ({ available: true, latestVersion: "0.1.0-alpha.90" })),
      installCliVersion: vi.fn(async () => {}),
      activateCliVersion: vi.fn(),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      reExecFromNewVersion: reExec,
    })

    await expect(runOuroCli(["up"], deps)).rejects.toThrow("__REEXEC__")

    expect(endCallOrder.indexOf("end")).toBeLessThan(endCallOrder.indexOf("reexec"))
  })

  it("calls end() before repair prompts (--no-repair path)", async () => {
    mocks.upProgressEnd.mockClear()
    const deps = makeDeps({
      checkSocketAlive: vi.fn().mockResolvedValueOnce(false).mockResolvedValue(true),
      startDaemonProcess: vi.fn(async () => ({ pid: 123 })),
    })

    // Make pollDaemonStartup return degraded agents
    const { pollDaemonStartup } = await import("../../../heart/daemon/startup-tui")
    vi.mocked(pollDaemonStartup).mockResolvedValueOnce({
      stable: [],
      degraded: [{ agent: "test", errorReason: "bad", fixHint: "fix it" }],
    })

    await runOuroCli(["up", "--no-repair"], deps)

    expect(mocks.upProgressEnd).toHaveBeenCalled()
  })

  it("reports pruned bundles via completePhase", async () => {
    mocks.upProgressCompletePhase.mockClear()
    mocks.pruneStaleEphemeralBundles.mockReturnValueOnce(["stale.ouro", "dead.ouro"])
    const deps = makeDeps()

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith(
      "bundle cleanup",
      expect.stringContaining("2"),
    )
  })

  it("reports singular pruned bundle without trailing s", async () => {
    mocks.upProgressCompletePhase.mockClear()
    mocks.pruneStaleEphemeralBundles.mockReturnValueOnce(["stale.ouro"])
    const deps = makeDeps()

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith(
      "bundle cleanup",
      "pruned 1 stale bundle",
    )
  })

  it("reports agent updates via completePhase", async () => {
    mocks.upProgressCompletePhase.mockClear()
    mocks.applyPendingUpdates.mockResolvedValueOnce({
      updated: [
        { agent: "alpha", from: "0.1.0-alpha.80", to: "0.1.0-alpha.90" },
        { agent: "beta", from: "0.1.0-alpha.80", to: "0.1.0-alpha.90" },
      ],
    })
    const deps = makeDeps()

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith(
      "agent updates",
      expect.stringContaining("2"),
    )
  })

  it("reports singular agent update without trailing s", async () => {
    mocks.upProgressCompletePhase.mockClear()
    mocks.applyPendingUpdates.mockResolvedValueOnce({
      updated: [
        { agent: "alpha", from: "0.1.0-alpha.80", to: "0.1.0-alpha.90" },
      ],
    })
    const deps = makeDeps()

    await runOuroCli(["up"], deps)

    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith(
      "agent updates",
      "1 agent to runtime 0.1.0-alpha.90 (was 0.1.0-alpha.80)",
    )
  })

  it("progress phases appear in correct order", async () => {
    const phaseOrder: string[] = []
    mocks.upProgressStartPhase.mockImplementation((label: string) => phaseOrder.push(`start:${label}`))
    mocks.upProgressCompletePhase.mockImplementation((label: string) => phaseOrder.push(`complete:${label}`))
    mocks.upProgressEnd.mockImplementation(() => phaseOrder.push("end"))

    const deps = makeDeps({
      checkForCliUpdate: vi.fn(async () => ({ available: false })),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
    })

    await runOuroCli(["up"], deps)

    const updateCheckStart = phaseOrder.indexOf("start:update check")
    const updateCheckComplete = phaseOrder.indexOf("complete:update check")
    const systemSetupStart = phaseOrder.indexOf("start:system setup")
    const daemonStart = phaseOrder.indexOf("start:starting daemon")
    const providerStart = phaseOrder.indexOf("start:provider checks")
    const end = phaseOrder.indexOf("end")

    expect(updateCheckStart).toBeGreaterThanOrEqual(0)
    expect(updateCheckComplete).toBeGreaterThan(updateCheckStart)
    expect(systemSetupStart).toBeGreaterThan(updateCheckComplete)
    expect(daemonStart).toBeGreaterThan(systemSetupStart)
    expect(providerStart).toBeGreaterThan(daemonStart)
    expect(end).toBeGreaterThan(daemonStart)
  })

  it("does not call writeStdout for progress messages (checking/starting/up to date)", async () => {
    const deps = makeDeps({
      checkForCliUpdate: vi.fn(async () => ({ available: false })),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
    })

    await runOuroCli(["up"], deps)

    const calls = (deps.writeStdout as ReturnType<typeof vi.fn>).mock.calls.map((c) => c[0] as string)
    expect(calls).not.toContain("checking for updates...")
    expect(calls).not.toContain("up to date.")
    expect(calls).not.toContain("starting daemon...")
  })

  it("prints what the boot sync probe saw in each bundle", async () => {
    const deps = makeDeps({
      checkForCliUpdate: vi.fn(async () => ({ available: false })),
      getCurrentCliVersion: vi.fn(() => "0.1.0-alpha.80"),
      runBootSyncProbeImpl: vi.fn(async () => ({
        findings: [],
        durationMs: 0,
        statuses: [
          { agent: "butler", text: "1 ahead, 0 behind origin/main" },
          { agent: "slugger", text: "sync paused until 2026-11-06T12:00:00.000Z" },
        ],
      })),
    })

    await runOuroCli(["up"], deps)

    const calls = (deps.writeStdout as ReturnType<typeof vi.fn>).mock.calls.map((c) => c[0] as string)
    expect(calls).toContain("sync status:\n  butler: 1 ahead, 0 behind origin/main\n  slugger: sync paused until 2026-11-06T12:00:00.000Z")
  })
})

describe("ouro up: replacement from inside the daemon's own process tree", () => {
  it("hands the replacement to a detached helper and stops before talking to the daemon it is about to lose", async () => {
    mocks.upProgressStartPhase.mockClear()
    mocks.upProgressCompletePhase.mockClear()
    mocks.upProgressEnd.mockClear()
    const sendCommand = vi.fn(async (_socketPath: string, command: { kind: string }) => {
      if (command.kind === "daemon.status") {
        const status = daemonStatusOk()
        return { ...status, data: { ...status.data, overview: { ...status.data.overview, version: "0.0.1-older" } } }
      }
      return { ok: true, summary: "ok" }
    })
    const handOffDaemonRuntimeReplacement = vi.fn(() => ({ pid: 4242, logPath: "/fixture/helper.log" }))
    const deps = makeDeps({
      checkSocketAlive: vi.fn(async () => true),
      sendCommand,
      handOffDaemonRuntimeReplacement,
      ensureDaemonBootPersistence: vi.fn(),
    })

    const result = await runOuroCli(["up"], deps)

    expect(handOffDaemonRuntimeReplacement).toHaveBeenCalledTimes(1)
    expect(result).toContain("a detached helper (pid 4242) is replacing 0.0.1-older ->")
    expect(deps.writeStdout).toHaveBeenCalledWith(result)
    expect(sendCommand).not.toHaveBeenCalledWith("/tmp/ouro-test.sock", { kind: "daemon.stop" })
    expect(deps.startDaemonProcess).not.toHaveBeenCalled()
    expect(deps.ensureDaemonBootPersistence).not.toHaveBeenCalled()
    expect(mocks.upProgressCompletePhase).toHaveBeenCalledWith("starting daemon", "handed to a detached helper")
    expect(mocks.upProgressStartPhase).not.toHaveBeenCalledWith("provider checks")
    expect(mocks.upProgressEnd).toHaveBeenCalled()
  })
})
