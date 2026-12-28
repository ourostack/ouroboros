import { afterEach, describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"

// Hoisted mocks (available before vi.mock factories run)
const mocks = vi.hoisted(() => ({
  applyPendingUpdates: vi.fn(async () => ({ updated: [] })),
  startUpdateChecker: vi.fn(),
  stopUpdateChecker: vi.fn(),
  emitNervesEvent: vi.fn(),
  refreshInstalledLauncher: vi.fn(),
  containerPolicy: null as null | { scheduler: "supercronic"; updates: "disabled" },
}))

vi.mock("../../../nerves/runtime", () => ({
  emitNervesEvent: (...a: any[]) => mocks.emitNervesEvent(...a),
}))

vi.mock("../../../heart/daemon/container-runtime", () => ({
  readContainerRuntimePolicy: () => mocks.containerPolicy,
}))

// Mock update-hooks module
vi.mock("../../../heart/versioning/update-hooks", () => ({
  applyPendingUpdates: (...a: any[]) => mocks.applyPendingUpdates(...a),
  registerUpdateHook: vi.fn(),
  getRegisteredHooks: vi.fn(() => []),
  clearRegisteredHooks: vi.fn(),
}))

vi.mock("../../../heart/versioning/ouro-path-installer", async (original) => ({
  ...await original<object>(),
  refreshInstalledLauncher: (...a: any[]) => mocks.refreshInstalledLauncher(...a),
}))

// Mock bundle-meta hook (daemon imports this)
vi.mock("../../../heart/daemon/hooks/bundle-meta", () => ({
  bundleMetaHook: vi.fn(),
}))

// Mock update-checker
vi.mock("../../../heart/versioning/update-checker", () => ({
  CLI_UPDATE_DIST_TAG: "latest",
  fetchNpmDistTagsRegistryJson: vi.fn(),
  startUpdateChecker: (...a: any[]) => mocks.startUpdateChecker(...a),
  stopUpdateChecker: (...a: any[]) => mocks.stopUpdateChecker(...a),
}))

// Mock staged-restart (daemon imports this)
vi.mock("../../../heart/versioning/staged-restart", () => ({
  performStagedRestart: vi.fn(),
}))

// Mock bundle-manifest to control getPackageVersion
vi.mock("../../../mind/bundle-manifest", () => ({
  getPackageVersion: vi.fn(() => "0.1.0-test"),
  getChangelogPath: vi.fn(() => "/mock/changelog.json"),
  backfillBundleMeta: vi.fn(),
  createBundleMeta: vi.fn(),
}))

import { OuroDaemon } from "../../../heart/daemon/daemon"
import { DAEMON_STDIO_LOG_ROTATION_INTERVAL_MS } from "../../../heart/daemon/daemon-log-rotation"

function tmpSocketPath(name: string): string {
  return path.join(os.tmpdir(), `${name}-${Date.now()}-${Math.random().toString(16).slice(2)}.sock`)
}

describe("daemon boot: applyPendingUpdates wiring", () => {
  afterEach(() => {
    vi.restoreAllMocks()
    mocks.applyPendingUpdates.mockClear()
    mocks.startUpdateChecker.mockClear()
    mocks.stopUpdateChecker.mockClear()
    mocks.emitNervesEvent.mockClear()
    mocks.containerPolicy = null
  })

  it.each([
    ["puts its version's launcher in place", null, 1],
    ["leaves the launcher alone where updates are off", { scheduler: "supercronic" as const, updates: "disabled" as const }, 0],
  ])("%s", async (_name, policy, times) => {
    mocks.refreshInstalledLauncher.mockClear()
    mocks.containerPolicy = policy
    const { daemon } = makeDaemon(tmpSocketPath("daemon-boot-launcher"))
    await daemon.start()
    await daemon.stop()
    expect(mocks.refreshInstalledLauncher).toHaveBeenCalledTimes(times)
    if (times) expect(mocks.refreshInstalledLauncher).toHaveBeenCalledWith({ homeDir: os.homedir(), runningFrom: expect.stringMatching(/heart[\\/]daemon$/) })
  })

  function makeDaemon(socketPath: string, bundlesRoot?: string, extra: Record<string, unknown> = { selfUpdateLauncher: null }) {
    const processManager = {
      listAgentSnapshots: vi.fn(() => []),
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      startAgent: vi.fn(async () => undefined),
      sendToAgent: vi.fn(),
    }

    const scheduler = {
      listJobs: vi.fn(() => []),
      triggerJob: vi.fn(async (jobId: string) => ({ ok: true, message: `triggered ${jobId}` })),
      reconcile: vi.fn(async () => undefined),
      recordTaskRun: vi.fn(async () => undefined),
    }

    const healthMonitor = {
      runChecks: vi.fn(async () => []),
    }

    const router = {
      send: vi.fn(async () => ({ id: "msg-1", queuedAt: "2026-03-05T23:00:00.000Z" })),
      pollInbox: vi.fn(() => []),
    }

    const senseManager = {
      startAutoStartSenses: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listSenseRows: vi.fn(() => []),
    }

    const daemon = new OuroDaemon({
      socketPath,
      processManager,
      scheduler,
      healthMonitor,
      router,
      bundlesRoot,
      senseManager,
      ...extra,
    } as any)
    return { daemon, processManager }
  }

  it("calls applyPendingUpdates with bundlesRoot and current version during start()", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-updates-"))
    const socketPath = tmpSocketPath("daemon-boot-updates")
    const { daemon } = makeDaemon(socketPath, bundlesRoot)

    await daemon.start()
    await daemon.stop()

    expect(mocks.applyPendingUpdates).toHaveBeenCalledTimes(1)
    expect(mocks.applyPendingUpdates).toHaveBeenCalledWith(bundlesRoot, "0.1.0-test")

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("calls applyPendingUpdates before startAutoStartAgents", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-order-"))
    const socketPath = tmpSocketPath("daemon-boot-order")
    const callOrder: string[] = []

    mocks.applyPendingUpdates.mockImplementation(async () => {
      callOrder.push("applyPendingUpdates")
    })

    const { daemon, processManager } = makeDaemon(socketPath, bundlesRoot)
    processManager.startAutoStartAgents.mockImplementation(async () => {
      callOrder.push("startAutoStartAgents")
    })

    await daemon.start()
    await daemon.stop()

    expect(callOrder).toEqual(["applyPendingUpdates", "startAutoStartAgents"])

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("starts update checker during start()", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-checker-"))
    const socketPath = tmpSocketPath("daemon-boot-checker")
    const { daemon } = makeDaemon(socketPath, bundlesRoot)

    await daemon.start()
    await daemon.stop()

    expect(mocks.startUpdateChecker).toHaveBeenCalledTimes(1)
    expect(mocks.startUpdateChecker).toHaveBeenCalledWith(
      expect.objectContaining({
        currentVersion: "0.1.0-test",
        deps: expect.objectContaining({ distTag: "latest" }),
      }),
    )
    expect(mocks.startUpdateChecker.mock.calls[0]?.[0]).not.toHaveProperty("onUpdate")

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("runs the unattended updater when the checker sees a newer release, where no launch agent does", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-self-update-"))
    const selfUpdateLauncher = vi.fn(async () => "started")
    const { daemon } = makeDaemon(tmpSocketPath("daemon-boot-self-update"), bundlesRoot, { selfUpdateLauncher })

    await daemon.start()
    await daemon.stop()

    const onUpdate = mocks.startUpdateChecker.mock.calls[0]?.[0]?.onUpdate
    expect(onUpdate).toEqual(expect.any(Function))
    await onUpdate({ available: true, latestVersion: "0.1.0-test.2" })
    expect(selfUpdateLauncher).toHaveBeenCalledOnce()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.self_update_launched",
      meta: { currentVersion: "0.1.0-test", latestVersion: "0.1.0-test.2", outcome: "started" },
    }))
    await onUpdate({ available: true })
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.self_update_launched", meta: expect.objectContaining({ latestVersion: null }),
    }))

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("stops update checker during stop()", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-stop-checker-"))
    const socketPath = tmpSocketPath("daemon-boot-stop-checker")
    const { daemon } = makeDaemon(socketPath, bundlesRoot)

    await daemon.start()
    mocks.stopUpdateChecker.mockClear()
    await daemon.stop()

    expect(mocks.stopUpdateChecker).toHaveBeenCalledTimes(1)

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("does not call applyPendingUpdates if daemon is already started", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-idempotent-"))
    const socketPath = tmpSocketPath("daemon-boot-idempotent")
    const { daemon } = makeDaemon(socketPath, bundlesRoot)

    await daemon.start()
    mocks.applyPendingUpdates.mockClear()
    await daemon.start() // second call should be no-op
    await daemon.stop()

    expect(mocks.applyPendingUpdates).not.toHaveBeenCalled()

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("skips update checker when daemon mode is dev", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-dev-mode-"))
    const socketPath = tmpSocketPath("daemon-boot-dev-mode")

    const processManager = {
      listAgentSnapshots: vi.fn(() => []),
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      startAgent: vi.fn(async () => undefined),
      sendToAgent: vi.fn(),
    }
    const scheduler = {
      listJobs: vi.fn(() => []),
      triggerJob: vi.fn(async (jobId: string) => ({ ok: true, message: `triggered ${jobId}` })),
      reconcile: vi.fn(async () => undefined),
      recordTaskRun: vi.fn(async () => undefined),
    }
    const healthMonitor = { runChecks: vi.fn(async () => []) }
    const router = {
      send: vi.fn(async () => ({ id: "msg-1", queuedAt: "2026-03-05T23:00:00.000Z" })),
      pollInbox: vi.fn(() => []),
    }
    const senseManager = {
      startAutoStartSenses: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listSenseRows: vi.fn(() => []),
    }

    const daemon = new OuroDaemon({
      socketPath,
      processManager,
      scheduler,
      healthMonitor,
      router,
      bundlesRoot,
      senseManager,
      mode: "dev",
    } as any)

    await daemon.start()
    await daemon.stop()

    expect(mocks.startUpdateChecker).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.update_checker_skip",
      meta: { reason: "dev mode" },
    }))

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("skips update application and checking when container policy disables updates", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-container-updates-disabled-"))
    const socketPath = tmpSocketPath("daemon-boot-container-updates-disabled")
    mocks.containerPolicy = { scheduler: "supercronic", updates: "disabled" }
    const { daemon } = makeDaemon(socketPath, bundlesRoot)

    await daemon.start()
    await daemon.stop()

    expect(mocks.applyPendingUpdates).not.toHaveBeenCalled()
    expect(mocks.startUpdateChecker).not.toHaveBeenCalled()
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.update_checker_skip",
      meta: { reason: "container policy" },
    }))

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("starts update checker when daemon mode is production", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-prod-mode-"))
    const socketPath = tmpSocketPath("daemon-boot-prod-mode")

    const processManager = {
      listAgentSnapshots: vi.fn(() => []),
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      startAgent: vi.fn(async () => undefined),
      sendToAgent: vi.fn(),
    }
    const scheduler = {
      listJobs: vi.fn(() => []),
      triggerJob: vi.fn(async (jobId: string) => ({ ok: true, message: `triggered ${jobId}` })),
      reconcile: vi.fn(async () => undefined),
      recordTaskRun: vi.fn(async () => undefined),
    }
    const healthMonitor = { runChecks: vi.fn(async () => []) }
    const router = {
      send: vi.fn(async () => ({ id: "msg-1", queuedAt: "2026-03-05T23:00:00.000Z" })),
      pollInbox: vi.fn(() => []),
    }
    const senseManager = {
      startAutoStartSenses: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listSenseRows: vi.fn(() => []),
    }

    const daemon = new OuroDaemon({
      socketPath,
      processManager,
      scheduler,
      healthMonitor,
      router,
      bundlesRoot,
      senseManager,
      mode: "production",
    } as any)

    await daemon.start()
    await daemon.stop()

    expect(mocks.startUpdateChecker).toHaveBeenCalledTimes(1)

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("runs stdio log rotation on start, repeats every 5 minutes, absorbs errors, and clears on stop", async () => {
    vi.useFakeTimers()
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-log-rot-"))
    const socketPath = tmpSocketPath("daemon-boot-log-rot")
    let calls = 0
    const rotate = vi.fn(() => {
      calls += 1
      if (calls === 2) throw new Error("transient rotation error")
    })
    const { daemon } = makeDaemon(socketPath, bundlesRoot, {
      selfUpdateLauncher: null,
      stdioLogRotation: rotate,
      frontendSocketServerFactory: vi.fn(async () => ({ stop: vi.fn(async () => undefined) })),
    })

    try {
      await daemon.start()
      expect(rotate).toHaveBeenCalledTimes(1)

      await vi.advanceTimersByTimeAsync(DAEMON_STDIO_LOG_ROTATION_INTERVAL_MS)
      expect(rotate).toHaveBeenCalledTimes(2)

      await vi.advanceTimersByTimeAsync(DAEMON_STDIO_LOG_ROTATION_INTERVAL_MS)
      expect(rotate).toHaveBeenCalledTimes(3)

      await daemon.stop()
      await vi.advanceTimersByTimeAsync(DAEMON_STDIO_LOG_ROTATION_INTERVAL_MS * 2)
      expect(rotate).toHaveBeenCalledTimes(3)
    } finally {
      vi.useRealTimers()
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("skips stdio log rotation when explicitly disabled with null", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-log-rot-off-"))
    const socketPath = tmpSocketPath("daemon-boot-log-rot-off")
    const { daemon } = makeDaemon(socketPath, bundlesRoot, {
      selfUpdateLauncher: null,
      stdioLogRotation: null,
    })

    try {
      await daemon.start()
      await daemon.stop()
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })
})
