import { afterAll, beforeAll, describe, expect, it, vi } from "vitest"
import { EventEmitter } from "events"
import * as fs from "fs"
import { createRequire } from "module"
import * as os from "os"
import * as path from "path"

// Otherwise a start here would leave its file in the real home.
vi.mock("../../../repertoire/running-commands", () => ({ markReplacingOuro: vi.fn() }))

// This suite tests the REAL default sendCommand transport with mocked net.
// Disable the socket-client vitest guard for the duration so the guard's
// no-op short circuit doesn't bypass the actual code paths under test.
beforeAll(async () => {
  const { __bypassVitestGuardForTests } = await import("../../../heart/daemon/socket-client")
  __bypassVitestGuardForTests(true)
})
afterAll(async () => {
  const { __bypassVitestGuardForTests } = await import("../../../heart/daemon/socket-client")
  __bypassVitestGuardForTests(false)
})

function withProcessPlatform(platform: NodeJS.Platform): () => void {
  const original = Object.getOwnPropertyDescriptor(process, "platform")
  Object.defineProperty(process, "platform", { value: platform, configurable: true })
  return () => {
    if (original) {
      Object.defineProperty(process, "platform", original)
    }
  }
}

function withStreamTTY(stream: NodeJS.ReadStream | NodeJS.WriteStream, isTTY: boolean): () => void {
  const original = Object.getOwnPropertyDescriptor(stream, "isTTY")
  Object.defineProperty(stream, "isTTY", { value: isTTY, configurable: true })
  return () => {
    if (original) {
      Object.defineProperty(stream, "isTTY", original)
    } else {
      Reflect.deleteProperty(stream, "isTTY")
    }
  }
}

function withSecretPromptTTY(): () => void {
  const restoreStdin = withStreamTTY(process.stdin, true)
  const restoreStdout = withStreamTTY(process.stdout, true)
  return () => {
    restoreStdout()
    restoreStdin()
  }
}

/**
 * The real friend store syncs to disk on every write: its temp file, then its folder twice. On a busy coverage
 * runner one sync can stall for seconds, which timed a link test out at 5 s (#1392). This counts those syncs
 * instead of waiting on the disk, so the write, rename and read-back stay real. It undoes itself when the test ends.
 */
async function countFriendStoreDiskSyncs(onTestFinished: (fn: () => void) => void): Promise<{ fileHandleSync: number; fsyncSync: number }> {
  const counts = { fileHandleSync: 0, fsyncSync: 0 }
  const probe = await fs.promises.open(__filename, "r")
  const fileHandlePrototype = Object.getPrototypeOf(probe) as { sync: () => Promise<void> }
  await probe.close()
  // The CommonJS fs object the store's own require("fs") reads; this file's ESM fs namespace can't be spied on.
  const nodeFs = createRequire(import.meta.url)("fs") as typeof fs
  const fileHandleSync = vi.spyOn(fileHandlePrototype, "sync").mockImplementation(async () => {
    counts.fileHandleSync += 1
  })
  const fsyncSync = vi.spyOn(nodeFs, "fsyncSync").mockImplementation(() => {
    counts.fsyncSync += 1
  })
  onTestFinished(() => {
    fileHandleSync.mockRestore()
    fsyncSync.mockRestore()
  })
  return counts
}

// These tests replace all of `net`, which this module calls as it loads.
vi.mock("../../../heart/connect-time", () => ({}))

describe("ouro service uninstall", () => {
  it("says it is stopping the daemon first, so the command it runs in is left alone", async () => {
    const markReplacingOuro = vi.fn()
    const uninstallLinuxService = vi.fn(() => { expect(markReplacingOuro).toHaveBeenCalledOnce(); return null })
    vi.resetModules()
    vi.doMock("../../../repertoire/running-commands", () => ({ markReplacingOuro }))
    vi.doMock("../../../heart/daemon/linux-service", async (importOriginal) => ({ ...await importOriginal<object>(), uninstallLinuxService }))
    try {
      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/cli-defaults")
      await createDefaultOuroCliDeps("/tmp/service.sock").linuxService!.uninstall()
      expect(uninstallLinuxService).toHaveBeenCalledOnce()
    } finally {
      vi.doUnmock("../../../heart/daemon/linux-service")
      vi.resetModules()
    }
  })
})

describe("daemon CLI default dependency branches", () => {
  it("constructs the Shepherd service lazily and requests quiescence on the configured daemon socket", async () => {
    vi.resetModules()
    const proof = { kind: "daemon_lifecycle", checkedAt: new Date().toISOString(), enabled: false, processState: "stopped" }
    const sendDaemonCommand = vi.fn(async () => ({ ok: true, data: proof }))
    const runShepherdOperation = vi.fn(async (
      command: import("../../../heart/shepherd/operations").ShepherdOperation,
      deps: import("../../../senses/shepherd/operations").ShepherdOperationDeps,
    ) => deps.senseStopped(command.agent))
    vi.doMock("../../../heart/daemon/socket-client", async () => ({
      ...await vi.importActual<typeof import("../../../heart/daemon/socket-client")>("../../../heart/daemon/socket-client"),
      sendDaemonCommand,
    }))
    vi.doMock("../../../senses/shepherd/operations", () => ({ runShepherdOperation }))
    try {
      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/cli-defaults")
      const { DEFAULT_DAEMON_COMMAND_TIMEOUT_MS } = await import("../../../heart/daemon/socket-client")
      const deps = createDefaultOuroCliDeps("/fixture/owner-daemon.sock")
      expect(runShepherdOperation).not.toHaveBeenCalled()
      const command = { kind: "shepherd.status" as const, agent: "ouro" }
      expect(await deps.runShepherdOperation!(command)).toEqual(proof)
      expect(runShepherdOperation).toHaveBeenCalledWith(command, expect.objectContaining({ senseStopped: expect.any(Function) }))
      expect(sendDaemonCommand).toHaveBeenCalledWith("/fixture/owner-daemon.sock", {
        kind: "daemon.shepherd_quiesce", agent: "ouro",
      }, { timeoutMs: DEFAULT_DAEMON_COMMAND_TIMEOUT_MS })
    } finally {
      vi.doUnmock("../../../heart/daemon/socket-client")
      vi.doUnmock("../../../senses/shepherd/operations")
      vi.resetModules()
    }
  })

  it("passes removable launchd deps and falls back to uid 0 when getuid is unavailable", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-deps-"))
    const restorePlatform = withProcessPlatform("darwin")
    const originalGetuid = Object.getOwnPropertyDescriptor(process, "getuid")
    const writeLaunchAgentPlist = vi.fn((deps: any) => {
      deps.mkdirp(path.join(tempHome, "Library", "LaunchAgents"))
    })

    try {
      Object.defineProperty(process, "getuid", { value: undefined, configurable: true })
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync: vi.fn() }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/daemon/launchd", async () => {
        const actual = await vi.importActual<typeof import("../../../heart/daemon/launchd")>("../../../heart/daemon/launchd")
        return { ...actual, writeLaunchAgentPlist }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../heart/daemon/daemon-health", () => ({
        getDefaultHealthPath: () => "/tmp/daemon-health.json",
        readHealth: vi.fn(() => null),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await deps.ensureDaemonBootPersistence?.("/tmp/daemon.sock")

      expect(writeLaunchAgentPlist).toHaveBeenCalledOnce()
      expect(writeLaunchAgentPlist).toHaveBeenCalledWith(
        expect.anything(),
        expect.objectContaining({
          logDir: path.join(tempHome, ".ouro-cli", "daemon", "logs"),
        }),
      )
    } finally {
      vi.doUnmock("../../../heart/daemon/launchd")
      restorePlatform()
      if (originalGetuid) {
        Object.defineProperty(process, "getuid", originalGetuid)
      } else {
        Reflect.deleteProperty(process, "getuid")
      }
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("uses detached default background CLI spawning", async () => {
    vi.resetModules()

    const unref = vi.fn()
    const spawn = vi.fn(() => ({
      pid: 54321,
      unref,
    }))

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn, execSync: vi.fn() }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await expect(deps.spawnBackgroundCli?.(["mail", "backfill-indexes", "--agent", "Slugger"])).resolves.toEqual({
        pid: 54321,
      })
      expect(spawn).toHaveBeenCalledWith(process.execPath, ["mail", "backfill-indexes", "--agent", "Slugger"], {
        detached: true,
        stdio: "ignore",
      })
      expect(unref).toHaveBeenCalledOnce()
    } finally {
      vi.doUnmock("../../../nerves/runtime")
    }
  })

  it("starts a frontend daemon only for a safe scoped agent", async () => {
    vi.resetModules()
    const unref = vi.fn()
    const spawn = vi.fn(() => ({ pid: 54321, unref }))
    const openSync = vi.fn(() => 10)
    const bootoutLaunchAgentByLabel = vi.fn()
    let restorePlatform = withProcessPlatform("darwin")

    try {
      vi.doMock("child_process", () => ({ spawn, execSync: vi.fn() }))
      vi.doMock("fs", async () => ({
        ...await vi.importActual<typeof import("fs")>("fs"),
        openSync,
      }))
      vi.doMock("../../../heart/identity", async () => ({
        ...await vi.importActual<typeof import("../../../heart/identity")>("../../../heart/identity"),
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
      }))
      vi.doMock("../../../heart/daemon/launchd", async () => ({
        ...await vi.importActual<typeof import("../../../heart/daemon/launchd")>("../../../heart/daemon/launchd"),
        bootoutLaunchAgentByLabel,
      }))

      const markReplacingOuro = vi.fn(() => expect(spawn).not.toHaveBeenCalled())
      vi.doMock("../../../repertoire/running-commands", () => ({ markReplacingOuro }))
      const { defaultStartDaemonForFrontend } = await import("../../../heart/daemon/cli-defaults")
      await expect(defaultStartDaemonForFrontend("/tmp/frontend.sock", "../boss"))
        .rejects.toThrow("safe agent name")
      await expect(defaultStartDaemonForFrontend("/tmp/frontend.sock", "boss"))
        .resolves.toEqual({ pid: 54321 })
      expect(bootoutLaunchAgentByLabel).toHaveBeenCalledOnce()

      expect(markReplacingOuro).toHaveBeenCalledOnce()
      markReplacingOuro.mockImplementation(() => undefined)

      restorePlatform()
      restorePlatform = withProcessPlatform("linux")
      vi.stubEnv("OURO_TURN", '{"trust":"friend"}')
      await expect(defaultStartDaemonForFrontend("/tmp/frontend-linux.sock", "boss-linux"))
        .resolves.toEqual({ pid: 54321 })
      expect(bootoutLaunchAgentByLabel).toHaveBeenCalledOnce()
      expect(spawn).toHaveBeenLastCalledWith(
        process.execPath,
        ["/mock/repo/dist/heart/daemon/daemon-entry.js", "--socket", "/tmp/frontend-linux.sock"],
        expect.objectContaining({
          detached: true,
          // The daemon outlives the shell it was started from, so it doesn't get that shell's turn.
          env: expect.objectContaining({ OURO_DAEMON_REQUIRED_AGENT: "boss-linux", OURO_TURN: undefined }),
        }),
      )
      expect(openSync).toHaveBeenCalledTimes(4)
      expect(unref).toHaveBeenCalledTimes(2)
    } finally {
      vi.unstubAllEnvs()
      restorePlatform()
      vi.doUnmock("fs")
      vi.doUnmock("../../../heart/identity")
      vi.doUnmock("../../../heart/daemon/launchd")
    }
  })

  it("uses the latest dist-tag for default CLI update checks", async () => {
    vi.resetModules()

    const checkForUpdate = vi.fn(async () => ({ available: false, latestVersion: "0.1.0-alpha.534" }))

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync: vi.fn() }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
      vi.doMock("../../../heart/versioning/update-checker", async () => {
        const actual = await vi.importActual<typeof import("../../../heart/versioning/update-checker")>("../../../heart/versioning/update-checker")
        return { ...actual, checkForUpdate }
      })

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await deps.checkForCliUpdate?.()

      expect(checkForUpdate).toHaveBeenCalledWith(
        expect.any(String),
        expect.objectContaining({ distTag: "latest" }),
      )
    } finally {
      vi.doUnmock("../../../heart/versioning/update-checker")
      vi.doUnmock("../../../nerves/runtime")
    }
  })

  it("returns a null pid when detached background launch does not expose one", async () => {
    vi.resetModules()

    const unref = vi.fn()
    const spawn = vi.fn(() => ({
      pid: undefined,
      unref,
    }))

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn, execSync: vi.fn() }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await expect(deps.spawnBackgroundCli?.(["mail", "backfill-indexes", "--agent", "Slugger"])).resolves.toEqual({
        pid: null,
      })
      expect(unref).toHaveBeenCalledOnce()
    } finally {
      vi.doUnmock("../../../nerves/runtime")
    }
  })

  it("persists a launch agent plist on darwin via default boot persistence", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-persist-"))
    const restorePlatform = withProcessPlatform("darwin")
    const execSync = vi.fn()

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await deps.ensureDaemonBootPersistence?.("/tmp/daemon.sock")

      const plistPath = path.join(tempHome, "Library", "LaunchAgents", "bot.ouro.daemon.plist")
      const logDir = path.join(tempHome, ".ouro-cli", "daemon", "logs")
      expect(fs.existsSync(plistPath)).toBe(true)
      expect(fs.existsSync(logDir)).toBe(true)
      expect(fs.existsSync(path.join(tempHome, "AgentBundles", "default.ouro"))).toBe(false)

      const plist = fs.readFileSync(plistPath, "utf-8")
      expect(plist).toContain(process.execPath)
      expect(plist).toContain("/mock/repo/dist/heart/daemon/daemon-entry.js")
      expect(plist).toContain("<key>RunAtLoad</key>")
      expect(plist).toContain(path.join(logDir, "ouro-daemon-stdout.log"))
      const printCalls = execSync.mock.calls.filter((c: unknown[]) => String(c[0]).includes("launchctl print gui/"))
      expect(printCalls.length).toBe(1)
    } finally {
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("detects whether the daemon launch agent is loaded", async () => {
    vi.resetModules()

    const { isDaemonLaunchAgentLoaded } = await import("../../../heart/daemon/cli-defaults")
    const exec = vi.fn()

    expect(isDaemonLaunchAgentLoaded({ exec, userUid: 501 })).toBe(true)
    expect(exec).toHaveBeenCalledWith("launchctl print gui/501/bot.ouro.daemon")

    exec.mockImplementationOnce(() => {
      throw new Error("not loaded")
    })
    expect(isDaemonLaunchAgentLoaded({ exec, userUid: 501 })).toBe(false)
  })

  it("uses default launchctl deps when checking whether the daemon launch agent is loaded", async () => {
    vi.resetModules()

    const originalGetuid = Object.getOwnPropertyDescriptor(process, "getuid")
    const execSync = vi.fn()

    try {
      Object.defineProperty(process, "getuid", { value: undefined, configurable: true })
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync }))

      const { isDaemonLaunchAgentLoaded } = await import("../../../heart/daemon/cli-defaults")

      expect(isDaemonLaunchAgentLoaded()).toBe(true)
      expect(execSync).toHaveBeenCalledWith("launchctl print gui/0/bot.ouro.daemon", { stdio: "ignore" })
    } finally {
      if (originalGetuid) {
        Object.defineProperty(process, "getuid", originalGetuid)
      } else {
        Reflect.deleteProperty(process, "getuid")
      }
    }
  })

  it("waits for a bootstrapped launch agent socket to settle", async () => {
    vi.resetModules()

    const { waitForBootstrappedDaemonSocket } = await import("../../../heart/daemon/cli-defaults")
    let nowMs = 0
    const sleep = vi.fn(async (ms: number) => { nowMs += ms })
    const checkSocketAlive = vi.fn(async () => checkSocketAlive.mock.calls.length >= 2)

    await waitForBootstrappedDaemonSocket("/tmp/daemon.sock", {
      checkSocketAlive,
      sleep,
      now: () => nowMs,
      timeoutMs: 500,
      initialSettleMs: 100,
      pollIntervalMs: 50,
      requiredConsecutiveAliveChecks: 2,
    })

    expect(sleep).toHaveBeenCalledWith(50)
    expect(checkSocketAlive).toHaveBeenCalledTimes(3)
  })

  it("emits a warning when a bootstrapped launch agent socket does not settle", async () => {
    vi.resetModules()

    const emitNervesEvent = vi.fn()
    try {
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))

      const { waitForBootstrappedDaemonSocket } = await import("../../../heart/daemon/cli-defaults")
      let nowMs = 0
      await waitForBootstrappedDaemonSocket("/tmp/daemon.sock", {
        checkSocketAlive: vi.fn(async () => false),
        sleep: vi.fn(async (ms: number) => { nowMs += ms }),
        now: () => nowMs,
        timeoutMs: 100,
        initialSettleMs: 0,
        pollIntervalMs: 50,
      })

      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "warn",
        event: "daemon.launchd_bootstrap_socket_wait_timeout",
        meta: expect.objectContaining({ socketPath: "/tmp/daemon.sock" }),
      }))
    } finally {
      vi.doUnmock("../../../nerves/runtime")
    }
  })

  it("starts the default daemon through launchd when the launch agent is unloaded", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-start-launchd-"))
    const restorePlatform = withProcessPlatform("darwin")
    const emitNervesEvent = vi.fn()
    const checkDaemonSocketAlive = vi.fn(async () => true)
    const spawn = vi.fn()
    const execSync = vi.fn((cmd: string) => {
      if (cmd.includes("launchctl print") && execSync.mock.calls.filter((call) => String(call[0]).includes("launchctl print")).length === 1) {
        throw new Error("not loaded")
      }
      if (cmd.includes("launchctl print")) return "    pid = 2468\n"
      return ""
    })

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn, execSync }))
      vi.doMock("../../../heart/daemon/socket-client", async () => {
        const actual = await vi.importActual<typeof import("../../../heart/daemon/socket-client")>("../../../heart/daemon/socket-client")
        return { ...actual, checkDaemonSocketAlive }
      })
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      const markerPath = path.join(tempHome, ".ouro-cli", "daemon", "runtime-replacement-pending")
      fs.mkdirSync(path.dirname(markerPath), { recursive: true })
      fs.writeFileSync(markerPath, "pending\n")

      vi.useFakeTimers()
      try {
        const startPromise = deps.startDaemonProcess("/tmp/daemon.sock")
        await vi.advanceTimersByTimeAsync(1_500)
        await expect(startPromise).resolves.toEqual({ pid: 2468 })
      } finally {
        vi.useRealTimers()
      }

      // A loaded plist means no replacement is stranded any more.
      expect(fs.existsSync(markerPath)).toBe(false)
      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl print gui/"), { stdio: "ignore" })
      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl bootstrap gui/"), { stdio: "ignore" })
      expect(spawn).not.toHaveBeenCalled()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.launchd_bootstrap_start",
      }))
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.launchd_bootstrap_end",
      }))
    } finally {
      vi.doUnmock("../../../heart/daemon/socket-client")
      vi.doUnmock("../../../nerves/runtime")
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("kickstarts the default daemon through launchd when the launch agent is loaded", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-start-launchd-loaded-"))
    const restorePlatform = withProcessPlatform("darwin")
    const emitNervesEvent = vi.fn()
    const checkDaemonSocketAlive = vi.fn(async () => true)
    const spawn = vi.fn()
    const execSync = vi.fn((cmd: string) => {
      if (cmd.includes("launchctl print")) return "no pid yet\n"
      return ""
    })

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn, execSync }))
      vi.doMock("../../../heart/daemon/socket-client", async () => {
        const actual = await vi.importActual<typeof import("../../../heart/daemon/socket-client")>("../../../heart/daemon/socket-client")
        return { ...actual, checkDaemonSocketAlive }
      })
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      vi.useFakeTimers()
      try {
        const startPromise = deps.startDaemonProcess("/tmp/daemon.sock")
        await vi.advanceTimersByTimeAsync(1_500)
        await expect(startPromise).resolves.toEqual({ pid: null })
      } finally {
        vi.useRealTimers()
      }

      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl kickstart -k gui/"), { stdio: "ignore" })
      expect(execSync).not.toHaveBeenCalledWith(expect.stringContaining("launchctl bootstrap gui/"), { stdio: "ignore" })
      expect(spawn).not.toHaveBeenCalled()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.launchd_bootstrap_end",
      }))
    } finally {
      vi.doUnmock("../../../heart/daemon/socket-client")
      vi.doUnmock("../../../nerves/runtime")
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("repairs a stale loaded launchd label when kickstart fails", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-start-launchd-stale-label-"))
    const restorePlatform = withProcessPlatform("darwin")
    const emitNervesEvent = vi.fn()
    const checkDaemonSocketAlive = vi.fn(async () => true)
    const spawn = vi.fn()
    const execSync = vi.fn((cmd: string) => {
      if (cmd.includes("launchctl print")) return "    pid = 8642\n"
      if (cmd.includes("launchctl kickstart")) throw new Error("service disappeared during kickstart")
      return ""
    })

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn, execSync }))
      vi.doMock("../../../heart/daemon/socket-client", async () => {
        const actual = await vi.importActual<typeof import("../../../heart/daemon/socket-client")>("../../../heart/daemon/socket-client")
        return { ...actual, checkDaemonSocketAlive }
      })
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      vi.useFakeTimers()
      try {
        const startPromise = deps.startDaemonProcess("/tmp/daemon.sock")
        await vi.advanceTimersByTimeAsync(1_500)
        await expect(startPromise).resolves.toEqual({ pid: 8642 })
      } finally {
        vi.useRealTimers()
      }

      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl kickstart -k gui/"), { stdio: "ignore" })
      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl bootout gui/"), { stdio: "ignore" })
      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl bootstrap gui/"), { stdio: "ignore" })
      expect(spawn).not.toHaveBeenCalled()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "warn",
        event: "daemon.launchd_kickstart_recovering",
        meta: expect.objectContaining({
          label: "bot.ouro.daemon",
          error: "service disappeared during kickstart",
        }),
      }))
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.launchd_bootstrap_end",
      }))
    } finally {
      vi.doUnmock("../../../heart/daemon/socket-client")
      vi.doUnmock("../../../nerves/runtime")
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("does not fall back to detached spawn when stale launchd label repair fails", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-start-launchd-repair-fails-"))
    const restorePlatform = withProcessPlatform("darwin")
    const emitNervesEvent = vi.fn()
    const spawn = vi.fn()
    const execSync = vi.fn((cmd: string) => {
      if (cmd.includes("launchctl print")) return "    pid = 9753\n"
      if (cmd.includes("launchctl kickstart")) throw "kickstart lost service"
      if (cmd.includes("launchctl bootstrap")) throw "bootstrap refused stale label"
      return ""
    })

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn, execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await expect(deps.startDaemonProcess("/tmp/daemon.sock")).resolves.toEqual({ pid: 9753 })

      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl kickstart -k gui/"), { stdio: "ignore" })
      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl bootout gui/"), { stdio: "ignore" })
      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl bootstrap gui/"), { stdio: "ignore" })
      expect(spawn).not.toHaveBeenCalled()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "warn",
        event: "daemon.launchd_kickstart_recovery_error",
        meta: expect.objectContaining({
          label: "bot.ouro.daemon",
          kickstartError: "kickstart lost service",
          recoveryError: "bootstrap refused stale label",
        }),
      }))
    } finally {
      vi.doUnmock("../../../nerves/runtime")
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("does not fall back to detached spawn when stale launchd label bootout repair throws", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-start-launchd-bootout-throws-"))
    const restorePlatform = withProcessPlatform("darwin")
    const emitNervesEvent = vi.fn()
    const spawn = vi.fn()
    const bootoutLaunchAgentByLabel = vi.fn(() => {
      throw new Error("bootout helper crashed")
    })
    const execSync = vi.fn((cmd: string) => {
      if (cmd.includes("launchctl print")) return "    pid = 6420\n"
      if (cmd.includes("launchctl kickstart")) throw new Error("kickstart lost service")
      return ""
    })

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn, execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/daemon/launchd", async () => {
        const actual = await vi.importActual<typeof import("../../../heart/daemon/launchd")>("../../../heart/daemon/launchd")
        return { ...actual, bootoutLaunchAgentByLabel }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await expect(deps.startDaemonProcess("/tmp/daemon.sock")).resolves.toEqual({ pid: 6420 })

      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl kickstart -k gui/"), { stdio: "ignore" })
      expect(bootoutLaunchAgentByLabel).toHaveBeenCalledOnce()
      expect(execSync).not.toHaveBeenCalledWith(expect.stringContaining("launchctl bootstrap gui/"), { stdio: "ignore" })
      expect(spawn).not.toHaveBeenCalled()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "warn",
        event: "daemon.launchd_kickstart_recovery_error",
        meta: expect.objectContaining({
          label: "bot.ouro.daemon",
          kickstartError: "kickstart lost service",
          recoveryError: "bootout helper crashed",
        }),
      }))
    } finally {
      vi.doUnmock("../../../heart/daemon/launchd")
      vi.doUnmock("../../../nerves/runtime")
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("keeps launchd as daemon owner when the post-start pid probe fails", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-start-launchd-pid-error-"))
    const restorePlatform = withProcessPlatform("darwin")
    const emitNervesEvent = vi.fn()
    const checkDaemonSocketAlive = vi.fn(async () => true)
    const spawn = vi.fn()
    const execSync = vi.fn((cmd: string) => {
      if (cmd.includes("launchctl print")) throw new Error("print unavailable")
      return ""
    })

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn, execSync }))
      vi.doMock("../../../heart/daemon/socket-client", async () => {
        const actual = await vi.importActual<typeof import("../../../heart/daemon/socket-client")>("../../../heart/daemon/socket-client")
        return { ...actual, checkDaemonSocketAlive }
      })
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      vi.useFakeTimers()
      try {
        const startPromise = deps.startDaemonProcess("/tmp/daemon.sock")
        await vi.advanceTimersByTimeAsync(1_500)
        await expect(startPromise).resolves.toEqual({ pid: null })
      } finally {
        vi.useRealTimers()
      }

      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl bootstrap gui/"), { stdio: "ignore" })
      expect(spawn).not.toHaveBeenCalled()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.launchd_bootstrap_end",
      }))
    } finally {
      vi.doUnmock("../../../heart/daemon/socket-client")
      vi.doUnmock("../../../nerves/runtime")
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("falls back to manual daemon start when launchd start throws a non-Error value", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-start-launchd-error-"))
    const restorePlatform = withProcessPlatform("darwin")
    const emitNervesEvent = vi.fn()
    const unref = vi.fn()
    const spawn = vi.fn(() => ({ pid: 1357, unref }))
    const execSync = vi.fn((cmd: string) => {
      if (cmd.includes("launchctl print")) throw new Error("not loaded")
      if (cmd.includes("launchctl bootstrap")) throw "bootstrap failed"
      return ""
    })

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn, execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await expect(deps.startDaemonProcess("/tmp/daemon.sock")).resolves.toEqual({ pid: 1357 })

      expect(spawn).toHaveBeenCalledWith(
        process.execPath,
        ["/mock/repo/dist/heart/daemon/daemon-entry.js", "--socket", "/tmp/daemon.sock"],
        expect.objectContaining({ detached: true }),
      )
      expect(unref).toHaveBeenCalledOnce()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "warn",
        event: "daemon.launchd_bootstrap_error",
        meta: expect.objectContaining({ error: "bootstrap failed" }),
      }))
    } finally {
      vi.doUnmock("../../../nerves/runtime")
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("falls back to manual daemon start when launchd start throws an Error", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-start-launchd-error-object-"))
    const restorePlatform = withProcessPlatform("darwin")
    const emitNervesEvent = vi.fn()
    const unref = vi.fn()
    const spawn = vi.fn(() => ({ pid: 2468, unref }))
    const execSync = vi.fn((cmd: string) => {
      if (cmd.includes("launchctl print")) throw new Error("not loaded")
      if (cmd.includes("launchctl bootstrap")) throw new Error("bootstrap failed as Error")
      return ""
    })

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn, execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await expect(deps.startDaemonProcess("/tmp/daemon.sock")).resolves.toEqual({ pid: 2468 })

      expect(spawn).toHaveBeenCalled()
      expect(unref).toHaveBeenCalledOnce()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "warn",
        event: "daemon.launchd_bootstrap_error",
        meta: expect.objectContaining({ error: "bootstrap failed as Error" }),
      }))
    } finally {
      vi.doUnmock("../../../nerves/runtime")
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("does not bootstrap launchd during post-start boot persistence", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-no-post-start-bootstrap-"))
    const restorePlatform = withProcessPlatform("darwin")
    const execSync = vi.fn((cmd: string) => {
      if (cmd.includes("launchctl print")) throw new Error("not loaded")
      return ""
    })

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await deps.ensureDaemonBootPersistence?.("/tmp/daemon.sock")

      expect(execSync).toHaveBeenCalledWith(expect.stringContaining("launchctl print gui/"), { stdio: "ignore" })
      expect(execSync).not.toHaveBeenCalledWith(expect.stringContaining("launchctl bootstrap gui/"), { stdio: "ignore" })
      expect(fs.existsSync(path.join(tempHome, "Library", "LaunchAgents", "bot.ouro.daemon.plist"))).toBe(true)
    } finally {
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("boots out a loaded launch agent label before replacing a daemon runtime", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-runtime-replace-"))
    const restorePlatform = withProcessPlatform("darwin")
    const originalGetuid = Object.getOwnPropertyDescriptor(process, "getuid")
    const execSync = vi.fn()

    try {
      Object.defineProperty(process, "getuid", { value: () => 501, configurable: true })
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      deps.prepareDaemonRuntimeReplacement?.()

      expect(fs.existsSync(path.join(tempHome, ".ouro-cli", "daemon", "runtime-replacement-pending"))).toBe(true)
      expect(execSync).toHaveBeenCalledWith("launchctl bootout gui/501/bot.ouro.daemon", { stdio: "ignore" })
      expect(execSync).toHaveBeenCalledWith("/bin/sleep 1", { stdio: "ignore" })
    } finally {
      restorePlatform()
      if (originalGetuid) {
        Object.defineProperty(process, "getuid", originalGetuid)
      } else {
        Reflect.deleteProperty(process, "getuid")
      }
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("falls back to uid 0 when preparing runtime replacement without getuid", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-runtime-replace-root-"))
    const restorePlatform = withProcessPlatform("darwin")
    const originalGetuid = Object.getOwnPropertyDescriptor(process, "getuid")
    const execSync = vi.fn()

    try {
      Object.defineProperty(process, "getuid", { value: undefined, configurable: true })
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      deps.prepareDaemonRuntimeReplacement?.()

      expect(execSync).toHaveBeenCalledWith("launchctl bootout gui/0/bot.ouro.daemon", { stdio: "ignore" })
      expect(execSync).toHaveBeenCalledWith("/bin/sleep 1", { stdio: "ignore" })
    } finally {
      restorePlatform()
      if (originalGetuid) {
        Object.defineProperty(process, "getuid", originalGetuid)
      } else {
        Reflect.deleteProperty(process, "getuid")
      }
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("skips daemon runtime replacement launchd bootout outside darwin", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-runtime-replace-nondarwin-"))
    const restorePlatform = withProcessPlatform("linux")
    const execSync = vi.fn()

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      deps.prepareDaemonRuntimeReplacement?.()

      expect(execSync).not.toHaveBeenCalled()
    } finally {
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("hands a runtime replacement started inside the daemon's launchd job to a detached ouro up", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-runtime-handoff-"))
    const restorePlatform = withProcessPlatform("darwin")
    const originalXpc = process.env.XPC_SERVICE_NAME
    const child = { pid: 4242, unref: vi.fn() }
    const spawn = vi.fn(() => child)
    const execSync = vi.fn()

    try {
      process.env.XPC_SERVICE_NAME = "bot.ouro.daemon"
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn, execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      const handoff = deps.handOffDaemonRuntimeReplacement?.()

      const logPath = path.join(tempHome, ".ouro-cli", "daemon", "logs", "runtime-replacement-helper.log")
      expect(handoff).toEqual({ pid: 4242, logPath })
      expect(fs.existsSync(logPath)).toBe(true)
      expect(spawn).toHaveBeenCalledWith(process.execPath, [process.argv[1], "up"], expect.objectContaining({ detached: true }))
      expect(child.unref).toHaveBeenCalled()
      expect(execSync).not.toHaveBeenCalled()
    } finally {
      if (originalXpc === undefined) delete process.env.XPC_SERVICE_NAME
      else process.env.XPC_SERVICE_NAME = originalXpc
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("uses the CurrentVersion symlink for version-managed production daemon plists", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-current-version-"))
    const restorePlatform = withProcessPlatform("darwin")
    const versionedRepoRoot = path.join(tempHome, ".ouro-cli", "versions", "0.1.0-alpha.547", "node_modules", "@ouro.bot", "cli")
    const currentEntryPath = path.join(tempHome, ".ouro-cli", "CurrentVersion", "node_modules", "@ouro.bot", "cli", "dist", "heart", "daemon", "daemon-entry.js")

    try {
      fs.mkdirSync(path.dirname(currentEntryPath), { recursive: true })
      fs.writeFileSync(currentEntryPath, "", "utf-8")

      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync: vi.fn() }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => versionedRepoRoot,
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await deps.ensureDaemonBootPersistence?.("/tmp/daemon.sock")

      const plist = fs.readFileSync(path.join(tempHome, "Library", "LaunchAgents", "bot.ouro.daemon.plist"), "utf-8")
      expect(plist).toContain(currentEntryPath)
      expect(plist).not.toContain(path.join(tempHome, ".ouro-cli", "versions", "0.1.0-alpha.547"))
    } finally {
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("reloads an existing launch agent plist on darwin via default boot persistence", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-reload-"))
    const restorePlatform = withProcessPlatform("darwin")
    const execSync = vi.fn()

    try {
      const plistPath = path.join(tempHome, "Library", "LaunchAgents", "bot.ouro.daemon.plist")
      fs.mkdirSync(path.dirname(plistPath), { recursive: true })
      fs.writeFileSync(plistPath, "old-plist", "utf-8")

      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await deps.ensureDaemonBootPersistence?.("/tmp/daemon.sock")

      // A loaded launch agent does not need a second bootstrap.
      const launchctlCalls = execSync.mock.calls.filter((c: unknown[]) => String(c[0]).includes("launchctl"))
      expect(launchctlCalls).toHaveLength(1)
      expect(String(launchctlCalls[0]?.[0])).toContain("launchctl print gui/")
    } finally {
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("emits a warning nerves event when entryPath does not exist on disk", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-boot-warn-"))
    const restorePlatform = withProcessPlatform("darwin")
    const emitNervesEvent = vi.fn()
    const execSync = vi.fn()

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await deps.ensureDaemonBootPersistence?.("/tmp/daemon.sock")

      // Plist should still be written (non-blocking warning)
      const plistPath = path.join(tempHome, "Library", "LaunchAgents", "bot.ouro.daemon.plist")
      expect(fs.existsSync(plistPath)).toBe(true)

      // Warning nerves event should have been emitted for missing entryPath
      expect(emitNervesEvent).toHaveBeenCalledWith(
        expect.objectContaining({
          level: "warn",
          event: "daemon.entry_path_missing",
          meta: expect.objectContaining({
            entryPath: "/mock/repo/dist/heart/daemon/daemon-entry.js",
          }),
        }),
      )
    } finally {
      restorePlatform()
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("skips default boot persistence outside darwin", async () => {
    vi.resetModules()

    const restorePlatform = withProcessPlatform("linux")
    const writeFileSync = vi.fn()
    const mkdirSync = vi.fn()

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn(), execSync: vi.fn() }))
      vi.doMock("fs", async () => {
        const actual = await vi.importActual<typeof import("fs")>("fs")
        return { ...actual, writeFileSync, mkdirSync }
      })
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return {
          ...actual,
          homedir: () => {
            throw new Error("homedir should not be consulted on linux")
          },
        }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await expect(Promise.resolve(deps.ensureDaemonBootPersistence?.("/tmp/daemon.sock"))).resolves.toBeUndefined()
      expect(writeFileSync).not.toHaveBeenCalled()
      expect(mkdirSync).not.toHaveBeenCalled()
    } finally {
      restorePlatform()
    }
  })

  it("uses default sendCommand transport and parses JSON responses", async () => {
    vi.resetModules()

    class MockConnection extends EventEmitter {
      write = vi.fn(() => {
        queueMicrotask(() => {
          this.emit("data", Buffer.from("{\"ok\":true,\"summary\":\"status-ok\"}", "utf-8"))
          this.emit("end")
        })
      })
      end = vi.fn()
    }

    const createConnection = vi.fn(() => {
      const conn = new MockConnection()
      queueMicrotask(() => conn.emit("connect"))
      return conn
    })

    vi.doMock("net", () => ({ createConnection }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../heart/daemon/daemon-health", () => ({
      getDefaultHealthPath: () => "/tmp/daemon-health.json",
      readHealth: vi.fn(() => null),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({
      existsSync: vi.fn(() => false),
      unlinkSync: vi.fn(),
      readFileSync: vi.fn(() => JSON.stringify({ version: "9.9.9" })),
      statSync: vi.fn(() => ({ mtime: new Date("2026-03-08T23:59:00.000Z") })),
    }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")
    const response = await deps.sendCommand("/tmp/daemon.sock", { kind: "daemon.status" })

    expect(createConnection).toHaveBeenCalledWith("/tmp/daemon.sock")
    expect(response.summary).toBe("status-ok")
    expect(typeof deps.fallbackPendingMessage).toBe("function")
  })

  it("returns daemon-stopped response when stop command receives empty payload", async () => {
    vi.resetModules()

    class MockConnection extends EventEmitter {
      write = vi.fn(() => {
        queueMicrotask(() => {
          this.emit("end")
        })
      })
      end = vi.fn()
    }

    const createConnection = vi.fn(() => {
      const conn = new MockConnection()
      queueMicrotask(() => conn.emit("connect"))
      return conn
    })

    vi.doMock("net", () => ({ createConnection }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../heart/daemon/daemon-health", () => ({
      getDefaultHealthPath: () => "/tmp/daemon-health.json",
      readHealth: vi.fn(() => null),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({
      existsSync: vi.fn(() => false),
      unlinkSync: vi.fn(),
      readFileSync: vi.fn(() => JSON.stringify({ version: "9.9.9" })),
      statSync: vi.fn(() => ({ mtime: new Date("2026-03-08T23:59:00.000Z") })),
    }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

    await expect(deps.sendCommand("/tmp/daemon.sock", { kind: "daemon.stop" })).resolves.toEqual({
      ok: true,
      message: "daemon stopped",
    })
  })

  it("rejects when default sendCommand receives non-json payload", async () => {
    vi.resetModules()

    class MockConnection extends EventEmitter {
      write = vi.fn(() => {
        queueMicrotask(() => {
          this.emit("data", Buffer.from("not-json", "utf-8"))
          this.emit("end")
        })
      })
      end = vi.fn()
    }

    const createConnection = vi.fn(() => {
      const conn = new MockConnection()
      queueMicrotask(() => conn.emit("connect"))
      return conn
    })

    vi.doMock("net", () => ({ createConnection }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../heart/daemon/daemon-health", () => ({
      getDefaultHealthPath: () => "/tmp/daemon-health.json",
      readHealth: vi.fn(() => null),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({ existsSync: vi.fn(() => false), unlinkSync: vi.fn() }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

    await expect(deps.sendCommand("/tmp/daemon.sock", { kind: "daemon.status" })).rejects.toBeDefined()
  })

  it("uses default daemon-start process launch and stdout writer", async () => {
    vi.resetModules()
    // An earlier test's os mock throws from homedir(); starting on Linux and `ouro up` both resolve the ouro home.
    vi.doUnmock("os")

    const restorePlatform = withProcessPlatform("linux")
    const unref = vi.fn()
    const spawn = vi.fn(() => ({ pid: undefined, unref }))
    const createConnection = vi.fn()
    const stdoutWrite = vi.spyOn(process.stdout, "write").mockImplementation(() => true)

    vi.doMock("child_process", () => ({ spawn }))
    vi.doMock("net", () => ({ createConnection }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../heart/daemon/daemon-health", () => ({
      getDefaultHealthPath: () => "/tmp/daemon-health.json",
      readHealth: vi.fn(() => null),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("../../../heart/daemon/startup-tui", () => ({
      defaultIsProcessAlive: vi.fn(() => true),
      pollDaemonStartup: vi.fn(async () => ({ stable: [], degraded: [] })),
    }))
    vi.doMock("fs", () => ({
      existsSync: vi.fn(() => false),
      unlinkSync: vi.fn(),
      readFileSync: vi.fn(() => JSON.stringify({ version: "9.9.9" })),
      readdirSync: vi.fn(() => []),
      rmSync: vi.fn(),
      openSync: vi.fn(() => 99),
      closeSync: vi.fn(),
      // `ouro up` takes the self-update lock before its update check.
      mkdirSync: vi.fn(),
      writeSync: vi.fn(),
    }))
    const { createDefaultOuroCliDeps, runOuroCli } = await import("../../../heart/daemon/daemon-cli")

    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")
    const started = await deps.startDaemonProcess("/tmp/daemon.sock")

    expect(spawn).toHaveBeenCalledWith(
      process.execPath,
      ["/mock/repo/dist/heart/daemon/daemon-entry.js", "--socket", "/tmp/daemon.sock"],
      expect.objectContaining({ detached: true, stdio: ["ignore", 99, 99] }),
    )
    expect(unref).toHaveBeenCalled()
    expect(started.pid).toBeNull()

    const result = await runOuroCli(["up"], {
      ...deps,
      readDaemonStartupTombstone: () => null,
      sendCommand: vi.fn(async (_socketPath, command) => {
        if (command.kind === "daemon.status") {
          return {
            ok: true,
            data: {
              overview: {
                daemon: "running",
                health: "ok",
                socketPath: "/tmp/daemon.sock",
                version: "9.9.9",
                workerCount: 0,
                senseCount: 0,
              },
              senses: [],
              workers: [],
            },
          }
        }
        return { ok: true, data: {} }
      }),
      checkSocketAlive: vi.fn().mockResolvedValueOnce(false).mockResolvedValueOnce(false).mockResolvedValue(true),
      cleanupStaleSocket: vi.fn(),
      readVersionIntent: () => null,
      getCurrentCliVersion: () => null,
      detectMode: () => "production" as const,
      healthFilePath: undefined,
      readHealthState: undefined,
      readHealthUpdatedAt: undefined,
      startupPollIntervalMs: 5,
      startupTimeoutMs: 20,
      startupRetryLimit: 0,
    })
    expect(result).toContain("daemon started")
    expect(stdoutWrite).toHaveBeenCalled()
    stdoutWrite.mockRestore()
    restorePlatform()
  })

  it("writes stdout messages with exactly one trailing newline", async () => {
    vi.resetModules()

    const stdoutWrite = vi.spyOn(process.stdout, "write").mockImplementation(() => true)

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../heart/daemon/daemon-health", () => ({
      getDefaultHealthPath: () => "/tmp/daemon-health.json",
      readHealth: vi.fn(() => null),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({
      existsSync: vi.fn(() => false),
      unlinkSync: vi.fn(),
      readdirSync: vi.fn(() => []),
    }))

    try {
      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")
      stdoutWrite.mockClear()

      deps.writeStdout("hello")
      deps.writeStdout("already-newlined\n")

      expect(stdoutWrite).toHaveBeenNthCalledWith(1, "hello\n")
      expect(stdoutWrite).toHaveBeenNthCalledWith(2, "already-newlined\n")
    } finally {
      stdoutWrite.mockRestore()
    }
  })

  it("resolves default current CLI version via homedir-backed version layout", async () => {
    vi.resetModules()

    const tempHome = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-current-version-"))
    const linkedVersionPath = path.join(tempHome, ".ouro-cli", "versions", "0.1.0-alpha.93")

    try {
      vi.doMock("net", () => ({ createConnection: vi.fn() }))
      vi.doMock("child_process", () => ({ spawn: vi.fn() }))
      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return { ...actual, homedir: () => tempHome }
      })
      vi.doMock("../../../heart/identity", () => ({
        getRepoRoot: () => "/mock/repo",
        getAgentBundlesRoot: () => "/mock/AgentBundles",
        getAgentDaemonLogsDir: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logs"),
        getAgentDaemonLoggingConfigPath: () => path.join(tempHome, "AgentBundles", "slugger.ouro", "state", "daemon", "logging.json"),
      }))
      vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
      vi.doMock("fs", async () => {
        const actual = await vi.importActual<typeof import("fs")>("fs")
        return {
          ...actual,
          existsSync: vi.fn(() => false),
          unlinkSync: vi.fn(),
          readdirSync: vi.fn(() => []),
          readlinkSync: vi.fn((target: fs.PathLike) => {
            if (String(target).endsWith(path.join(".ouro-cli", "CurrentVersion"))) {
              return linkedVersionPath
            }
            throw new Error(`unexpected readlink target: ${String(target)}`)
          }),
        }
      })

      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      expect(deps.getCurrentCliVersion?.()).toBe("0.1.0-alpha.93")
    } finally {
      fs.rmSync(tempHome, { recursive: true, force: true })
    }
  })

  it("checks socket liveness and cleans stale socket before start", async () => {
    vi.resetModules()

    const existsSync = vi.fn(() => true)
    const unlinkSync = vi.fn()
    const createConnection = vi.fn(() => {
      const conn = new EventEmitter() as EventEmitter & {
        write: (chunk: string) => void
        end: () => void
      }
      // Emit the ECONNREFUSED error from `write` instead of `end`, because
      // the socket-client no longer calls client.end() after writing (that
      // was causing the server's allowHalfOpen:false to auto-close the
      // server side — see the MCP empty-response fix).
      conn.write = vi.fn(() => {
        queueMicrotask(() => {
          conn.emit("error", Object.assign(new Error("refused"), { code: "ECONNREFUSED" }))
        })
      })
      conn.end = vi.fn()
      queueMicrotask(() => conn.emit("connect"))
      return conn
    })

    vi.doMock("net", () => ({ createConnection }))
    vi.doMock("child_process", () => ({ spawn: vi.fn(() => ({ pid: 1, unref: vi.fn() })) }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({ existsSync, unlinkSync }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

    await expect(deps.checkSocketAlive("/tmp/daemon.sock")).resolves.toBe(false)
    deps.cleanupStaleSocket("/tmp/daemon.sock")

    expect(existsSync).toHaveBeenCalledWith("/tmp/daemon.sock")
    expect(unlinkSync).toHaveBeenCalledWith("/tmp/daemon.sock")
  })

  it("handles repeated liveness finalize calls without double resolve", async () => {
    vi.resetModules()

    const createConnection = vi.fn(() => {
      const conn = new EventEmitter() as EventEmitter & {
        write: (chunk: string) => void
        end: () => void
        setTimeout: (ms: number, cb: () => void) => void
      }
      // Emit both error and end from `write` (socket-client no longer
      // calls client.end() after writing). This exercises the double-
      // finalize guard: error triggers finalize(false), then end tries
      // to finalize again but the `done` flag short-circuits.
      conn.write = vi.fn(() => {
        queueMicrotask(() => {
          conn.emit("error", new Error("first failure"))
          conn.emit("end")
        })
      })
      conn.end = vi.fn()
      conn.setTimeout = vi.fn()
      queueMicrotask(() => conn.emit("connect"))
      return conn
    })

    vi.doMock("net", () => ({ createConnection }))
    vi.doMock("child_process", () => ({ spawn: vi.fn(() => ({ pid: 1, unref: vi.fn() })) }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({ existsSync: vi.fn(() => false), unlinkSync: vi.fn() }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")
    await expect(deps.checkSocketAlive("/tmp/daemon.sock")).resolves.toBe(false)
  })

  it("formats fallback command responses from socket results", async () => {
    vi.resetModules()

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({ readdirSync: vi.fn(() => []), readFileSync: vi.fn(), existsSync: vi.fn(() => false), unlinkSync: vi.fn() }))

    const { runOuroCli } = await import("../../../heart/daemon/daemon-cli")

    const baseDeps = {
      socketPath: "/tmp/daemon.sock",
      startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
      writeStdout: vi.fn(),
      checkSocketAlive: vi.fn(async () => true),
      cleanupStaleSocket: vi.fn(),
      fallbackPendingMessage: vi.fn(() => "/tmp/pending.jsonl"),
    }

    const okOnly = await runOuroCli(["status"], {
      ...baseDeps,
      sendCommand: vi.fn(async () => ({ ok: true })),
    })
    expect(okOnly).toBe("ok")

    const unknownError = await runOuroCli(["status"], {
      ...baseDeps,
      sendCommand: vi.fn(async () => ({ ok: false })),
    })
    expect(unknownError).toContain("unknown error")
  })

  it("writes pending fallback file under target bundle inbox", async () => {
    vi.resetModules()

    const appendFileSync = vi.fn()
    const mkdirSync = vi.fn()
    const existsSync = vi.fn(() => false)
    const unlinkSync = vi.fn()
    vi.doMock("fs", () => ({ appendFileSync, mkdirSync, existsSync, unlinkSync }))
    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")
    const path = deps.fallbackPendingMessage({
      kind: "message.send",
      from: "ouro-cli",
      to: "slugger",
      content: "hello",
      sessionId: "s1",
      taskRef: "t1",
    })

    expect(path).toBe("/mock/AgentBundles/slugger.ouro/inbox/pending.jsonl")
    expect(mkdirSync).toHaveBeenCalledWith("/mock/AgentBundles/slugger.ouro/inbox", { recursive: true })
    expect(appendFileSync).toHaveBeenCalledWith(
      "/mock/AgentBundles/slugger.ouro/inbox/pending.jsonl",
      expect.stringContaining("\"taskRef\":\"t1\""),
      "utf-8",
    )
  })

  it("handles missing stale socket and fallback messages without session/task metadata", async () => {
    vi.resetModules()

    const appendFileSync = vi.fn()
    const mkdirSync = vi.fn()
    const existsSync = vi.fn(() => false)
    const unlinkSync = vi.fn()
    vi.doMock("fs", () => ({ appendFileSync, mkdirSync, existsSync, unlinkSync }))
    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")
    deps.cleanupStaleSocket("/tmp/daemon.sock")
    const pendingPath = deps.fallbackPendingMessage({
      kind: "message.send",
      from: "ouro-cli",
      to: "slugger",
      content: "hello again",
    })

    expect(pendingPath).toBe("/mock/AgentBundles/slugger.ouro/inbox/pending.jsonl")
    expect(unlinkSync).not.toHaveBeenCalled()
    expect(appendFileSync).toHaveBeenCalledWith(
      "/mock/AgentBundles/slugger.ouro/inbox/pending.jsonl",
      expect.stringContaining("\"content\":\"hello again\""),
      "utf-8",
    )
  })

  it("rejects empty non-stop responses from default sendCommand", async () => {
    vi.resetModules()

    class MockConnection extends EventEmitter {
      write = vi.fn(() => {
        queueMicrotask(() => {
          this.emit("end")
        })
      })
      end = vi.fn()
    }

    const createConnection = vi.fn(() => {
      const conn = new MockConnection()
      queueMicrotask(() => conn.emit("connect"))
      return conn
    })

    vi.doMock("net", () => ({ createConnection }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({ existsSync: vi.fn(() => false), unlinkSync: vi.fn() }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

    await expect(deps.sendCommand("/tmp/daemon.sock", { kind: "daemon.status" })).rejects.toThrow(
      "Daemon returned empty response.",
    )
  })

  it("parses liveness responses for success, invalid json, and empty payload", async () => {
    vi.resetModules()

    class MockConnection extends EventEmitter {
      write = vi.fn()
      end = vi.fn()
      setTimeout = vi.fn((_ms: number, _cb: () => void) => this)
    }

    let invocation = 0
    const createConnection = vi.fn(() => {
      invocation += 1
      const conn = new MockConnection()
      queueMicrotask(() => {
        conn.emit("connect")
        if (invocation === 1) {
          conn.emit("data", Buffer.from("{\"ok\":true}", "utf-8"))
        } else if (invocation === 2) {
          conn.emit("data", Buffer.from("not-json", "utf-8"))
        }
        conn.emit("end")
      })
      return conn
    })

    vi.doMock("net", () => ({ createConnection }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({ existsSync: vi.fn(() => false), unlinkSync: vi.fn() }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

    await expect(deps.checkSocketAlive("/tmp/daemon.sock")).resolves.toBe(true)
    await expect(deps.checkSocketAlive("/tmp/daemon.sock")).resolves.toBe(false)
    await expect(deps.checkSocketAlive("/tmp/daemon.sock")).resolves.toBe(false)
  })

  it("returns false on liveness timeout and rethrows non-message send failures", async () => {
    vi.resetModules()

    class MockConnection extends EventEmitter {
      write = vi.fn()
      end = vi.fn()
      destroy = vi.fn()
      setTimeout = vi.fn((_ms: number, callback: () => void) => {
        queueMicrotask(() => callback())
        return this
      })
    }

    const createConnection = vi.fn(() => new MockConnection())
    vi.doMock("net", () => ({ createConnection }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({
      readdirSync: vi.fn(() => []), readFileSync: vi.fn(), existsSync: vi.fn(() => false), unlinkSync: vi.fn(),
      readlinkSync: vi.fn(() => { throw Object.assign(new Error("no CurrentVersion link"), { code: "ENOENT" }) }),
    }))

    const { createDefaultOuroCliDeps, runOuroCli } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

    await expect(deps.checkSocketAlive("/tmp/daemon.sock")).resolves.toBe(false)
    const statusResult = await runOuroCli(["status"], {
      ...deps,
      sendCommand: vi.fn(async () => {
        const error = new Error("daemon unreachable") as Error & { code?: string }
        error.code = "ENOENT"
        throw error
      }),
      writeStdout: vi.fn(),
      startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
      checkSocketAlive: vi.fn(async () => true),
      cleanupStaleSocket: vi.fn(),
      fallbackPendingMessage: vi.fn(() => "/tmp/pending.jsonl"),

    })

    expect(statusResult).toContain("stopped")
    expect(statusResult).toContain("daemon not running; run `ouro up`")

    await expect(runOuroCli(["status"], {
      ...deps,
      sendCommand: vi.fn(async () => {
        throw new Error("daemon unreachable")
      }),
      writeStdout: vi.fn(),
      startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
      checkSocketAlive: vi.fn(async () => true),
      cleanupStaleSocket: vi.fn(),
      fallbackPendingMessage: vi.fn(() => "/tmp/pending.jsonl"),

    })).rejects.toThrow("daemon unreachable")
  })

  it("returns a friendly message when stop is requested and the daemon socket is missing", async () => {
    vi.resetModules()

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({
      readdirSync: vi.fn(() => []),
      existsSync: vi.fn(() => false),
      unlinkSync: vi.fn(),
      readFileSync: vi.fn(() => JSON.stringify({ version: "9.9.9" })),
      statSync: vi.fn(() => ({ mtime: new Date("2026-03-08T23:59:00.000Z") })),
    }))

    const { runOuroCli } = await import("../../../heart/daemon/daemon-cli")
    const result = await runOuroCli(["stop"], {
      socketPath: "/tmp/daemon.sock",
      sendCommand: vi.fn(async () => {
        const error = new Error("missing socket") as Error & { code?: string }
        error.code = "ENOENT"
        throw error
      }),
      writeStdout: vi.fn(),
      startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
      checkSocketAlive: vi.fn().mockResolvedValueOnce(false).mockResolvedValue(true),
      cleanupStaleSocket: vi.fn(),
      fallbackPendingMessage: vi.fn(() => "/tmp/pending.jsonl"),

    })

    expect(result).toBe("daemon not running")
  })

  it("rethrows status errors whose code property is present but undefined", async () => {
    vi.resetModules()

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", async () => {
      const actual = await vi.importActual<typeof import("fs")>("fs")
      return { ...actual }
    })

    const { runOuroCli } = await import("../../../heart/daemon/daemon-cli")

    await expect(runOuroCli(["status"], {
      socketPath: "/tmp/daemon.sock",
      sendCommand: vi.fn(async () => {
        const error = new Error("mystery failure") as Error & { code?: string | undefined }
        error.code = undefined
        throw error
      }),
      writeStdout: vi.fn(),
      startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
      checkSocketAlive: vi.fn().mockResolvedValueOnce(false).mockResolvedValue(true),
      cleanupStaleSocket: vi.fn(),
      fallbackPendingMessage: vi.fn(() => "/tmp/pending.jsonl"),

    })).rejects.toThrow("mystery failure")
  })

  it("default link command persists external identity on friend record", async ({ onTestFailed, onTestFinished }) => {
    const started = performance.now()
    const phaseStartsMs: Record<string, number> = { setup: 0 }
    const diskSyncs = await countFriendStoreDiskSyncs(onTestFinished)
    onTestFailed(() => {
      process.stderr.write(`[friend-link-timing] ${JSON.stringify({
        phaseStartsMs,
        diskSyncs,
        failedAfterMs: Math.round(performance.now() - started),
      })}\n`)
    })
    vi.resetModules()

    const tmpBundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-link-defaults-"))
    const friendPath = path.join(tmpBundlesRoot, "slugger.ouro", "friends")
    fs.mkdirSync(friendPath, { recursive: true })
    fs.writeFileSync(path.join(tmpBundlesRoot, "slugger.ouro", "agent.json"), "{}")
    fs.writeFileSync(
      path.join(friendPath, "friend-1.json"),
      JSON.stringify({
        id: "friend-1",
        name: "Jordan",
        role: "primary",
        trustLevel: "family",
        connections: [],
        externalIds: [],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        totalTokens: 0,
        createdAt: "2026-03-07T00:00:00.000Z",
        updatedAt: "2026-03-07T00:00:00.000Z",
        schemaVersion: 1,
      }, null, 2),
      "utf-8",
    )

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("fs", async () => {
      const actual = await vi.importActual<typeof import("fs")>("fs")
      return { ...actual }
    })
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => tmpBundlesRoot,
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

    phaseStartsMs.import = Math.round(performance.now() - started)
    const { createDefaultOuroCliDeps, runOuroCli } = await import("../../../heart/daemon/daemon-cli")
    phaseStartsMs.dependencies = Math.round(performance.now() - started)
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")
    phaseStartsMs.link = Math.round(performance.now() - started)
    const result = await runOuroCli([
      "link",
      "slugger",
      "--friend",
      "friend-1",
      "--provider",
      "aad",
      "--external-id",
      "aad-user-100",
    ], {
      ...deps,
      writeStdout: vi.fn(),
    })

    phaseStartsMs.readback = Math.round(performance.now() - started)
    expect(result).toContain("linked aad:aad-user-100 to friend-1")
    // The store reached its disk barriers through the stubs, so no real sync could stall this test.
    expect(diskSyncs.fileHandleSync).toBeGreaterThan(0)
    expect(diskSyncs.fsyncSync).toBeGreaterThan(0)
    const saved = JSON.parse(fs.readFileSync(path.join(friendPath, "friend-1.json"), "utf-8")) as {
      externalIds: Array<{ provider: string; externalId: string }>
    }
    expect(saved.externalIds).toEqual([
      expect.objectContaining({
        provider: "aad",
        externalId: "aad-user-100",
      }),
    ])
  })

  it("default link command reports friend-not-found when record does not exist", async () => {
    vi.resetModules()

    const tmpBundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-link-missing-"))
    const friendPath = path.join(tmpBundlesRoot, "slugger.ouro", "friends")
    fs.mkdirSync(friendPath, { recursive: true })
    fs.writeFileSync(path.join(tmpBundlesRoot, "slugger.ouro", "agent.json"), "{}")

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("fs", async () => {
      const actual = await vi.importActual<typeof import("fs")>("fs")
      return { ...actual }
    })
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => tmpBundlesRoot,
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

    const { createDefaultOuroCliDeps, runOuroCli } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")
    const result = await runOuroCli([
      "link",
      "slugger",
      "--friend",
      "missing-friend",
      "--provider",
      "aad",
      "--external-id",
      "aad-user-404",
    ], {
      ...deps,
      writeStdout: vi.fn(),
    })

    expect(result).toBe("friend not found: missing-friend")
  })

  it("default link command is idempotent when identity already linked", async () => {
    vi.resetModules()

    const tmpBundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-link-duplicate-"))
    const friendPath = path.join(tmpBundlesRoot, "slugger.ouro", "friends")
    fs.mkdirSync(friendPath, { recursive: true })
    fs.writeFileSync(path.join(tmpBundlesRoot, "slugger.ouro", "agent.json"), "{}")
    fs.writeFileSync(
      path.join(friendPath, "friend-1.json"),
      JSON.stringify({
        id: "friend-1",
        name: "Jordan",
        role: "primary",
        trustLevel: "family",
        connections: [],
        externalIds: [{ provider: "aad", externalId: "aad-user-100", linkedAt: "2026-03-07T00:00:00.000Z" }],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        totalTokens: 0,
        createdAt: "2026-03-07T00:00:00.000Z",
        updatedAt: "2026-03-07T00:00:00.000Z",
        schemaVersion: 1,
      }, null, 2),
      "utf-8",
    )

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("fs", async () => {
      const actual = await vi.importActual<typeof import("fs")>("fs")
      return { ...actual }
    })
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => tmpBundlesRoot,
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

    const { createDefaultOuroCliDeps, runOuroCli } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")
    const result = await runOuroCli([
      "link",
      "slugger",
      "--friend",
      "friend-1",
      "--provider",
      "aad",
      "--external-id",
      "aad-user-100",
    ], {
      ...deps,
      writeStdout: vi.fn(),
    })

    expect(result).toBe("identity already linked: aad:aad-user-100")
    const saved = JSON.parse(fs.readFileSync(path.join(friendPath, "friend-1.json"), "utf-8")) as {
      externalIds: Array<{ provider: string; externalId: string }>
    }
    expect(saved.externalIds).toHaveLength(1)
  })

  it("links friend identity using default friend store when no friendStore dep", async ({ onTestFinished }) => {
    const diskSyncs = await countFriendStoreDiskSyncs(onTestFinished)
    vi.resetModules()

    const tmpBundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-link-fallback-linker-"))
    const friendPath = path.join(tmpBundlesRoot, "slugger.ouro", "friends")
    fs.mkdirSync(friendPath, { recursive: true })
    fs.writeFileSync(path.join(tmpBundlesRoot, "slugger.ouro", "agent.json"), "{}")
    fs.writeFileSync(
      path.join(friendPath, "friend-1.json"),
      JSON.stringify({
        id: "friend-1",
        name: "Jordan",
        role: "primary",
        trustLevel: "family",
        connections: [],
        externalIds: [],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        totalTokens: 0,
        createdAt: "2026-03-07T00:00:00.000Z",
        updatedAt: "2026-03-07T00:00:00.000Z",
        schemaVersion: 1,
      }, null, 2),
      "utf-8",
    )

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("fs", async () => {
      const actual = await vi.importActual<typeof import("fs")>("fs")
      return { ...actual }
    })
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => tmpBundlesRoot,
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

    const { createDefaultOuroCliDeps, runOuroCli } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")
    const result = await runOuroCli([
      "link",
      "slugger",
      "--friend",
      "friend-1",
      "--provider",
      "aad",
      "--external-id",
      "aad-user-222",
    ], {
      ...deps,
      writeStdout: vi.fn(),
    })

    expect(result).toContain("linked aad:aad-user-222 to friend-1")
    expect(diskSyncs.fileHandleSync).toBeGreaterThan(0)
    expect(diskSyncs.fsyncSync).toBeGreaterThan(0)
  })

  it("uses default promptInput and trims readline responses", async () => {
    vi.resetModules()

    const question = vi.fn(async () => "  yes  ")
    const close = vi.fn()
    const createInterface = vi.fn(() => ({
      once: vi.fn(),
      question,
      close,
    }))

    vi.doMock("readline/promises", () => ({ createInterface }))
    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({ existsSync: vi.fn(() => false), unlinkSync: vi.fn(), readdirSync: vi.fn(() => []) }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

    const value = await deps.promptInput!("Continue? ")
    expect(value).toBe("yes")
    expect(question).toHaveBeenCalledWith("Continue? ")
    expect(close).toHaveBeenCalledTimes(1)

    vi.stubEnv("OURO_UNATTENDED", "1")
    try {
      expect(await deps.promptInput!("Continue? ")).toBe("")
    } finally {
      vi.unstubAllEnvs()
    }
    expect(question).toHaveBeenCalledTimes(1)
  })

  it("uses default promptSecret and trims readline responses", async () => {
    vi.resetModules()

    const restoreTTY = withSecretPromptTTY()
    const close = vi.fn()
    const originalWriteToOutput = vi.fn()
    let iface!: {
      question: ReturnType<typeof vi.fn>
      close: ReturnType<typeof vi.fn>
      once: ReturnType<typeof vi.fn>
      _writeToOutput: (text: string) => void
    }
    const question = vi.fn((prompt: string, callback: (answer: string) => void) => {
      iface._writeToOutput(prompt)
      setImmediate(() => {
        iface._writeToOutput("typed-secret")
        callback("  hush  ")
      })
    })
    const createInterface = vi.fn(() => {
      iface = {
        once: vi.fn(),
        question,
        close,
        _writeToOutput: originalWriteToOutput,
      }
      return iface
    })
    const stdoutWrite = vi.spyOn(process.stdout, "write").mockImplementation(() => true)

    vi.doMock("readline", () => ({ createInterface }))
    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({ existsSync: vi.fn(() => false), unlinkSync: vi.fn(), readdirSync: vi.fn(() => []) }))

    try {
      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      const value = await deps.promptSecret!("Secret: ")
      expect(value).toBe("hush")
      expect(question).toHaveBeenCalledWith("Secret: ", expect.any(Function))
      expect(originalWriteToOutput).toHaveBeenCalledWith("Secret: ")
      expect(originalWriteToOutput).not.toHaveBeenCalledWith("typed-secret")
      expect(stdoutWrite).toHaveBeenCalledWith("\n")
      expect(close).toHaveBeenCalledTimes(1)
    } finally {
      stdoutWrite.mockRestore()
      restoreTTY()
    }
  })

  it("uses default promptSecret when readline has no output hook", async () => {
    vi.resetModules()

    const restoreTTY = withSecretPromptTTY()
    const question = vi.fn((_prompt: string, callback: (answer: string) => void) => {
      callback("  still-hush  ")
    })
    const close = vi.fn()
    const createInterface = vi.fn(() => ({
      once: vi.fn(),
      question,
      close,
    }))
    const stdoutWrite = vi.spyOn(process.stdout, "write").mockImplementation(() => true)

    vi.doMock("readline", () => ({ createInterface }))
    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({ existsSync: vi.fn(() => false), unlinkSync: vi.fn(), readdirSync: vi.fn(() => []) }))

    try {
      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      const value = await deps.promptSecret!("Secret: ")
      expect(value).toBe("still-hush")
      expect(question).toHaveBeenCalledWith("Secret: ", expect.any(Function))
      expect(close).toHaveBeenCalledTimes(1)
    } finally {
      stdoutWrite.mockRestore()
      restoreTTY()
    }
  })

  it("rejects default promptSecret outside an interactive terminal", async () => {
    vi.resetModules()

    const restoreStdinTTY = withStreamTTY(process.stdin, false)
    const restoreStdoutTTY = withStreamTTY(process.stdout, true)

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({ existsSync: vi.fn(() => false), unlinkSync: vi.fn(), readdirSync: vi.fn(() => []) }))

    try {
      const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
      const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

      await expect(deps.promptSecret!("Secret: ")).rejects.toThrow(
        "vault unlock secret entry requires an interactive terminal",
      )
    } finally {
      restoreStdoutTTY()
      restoreStdinTTY()
    }
  })

  it("default discovery filters disabled/invalid bundles and sorts enabled agents", async () => {
    vi.resetModules()

    const tmpBundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-discovery-defaults-"))
    const makeBundle = (name: string, configRaw: string): void => {
      const dir = path.join(tmpBundlesRoot, `${name}.ouro`)
      fs.mkdirSync(dir, { recursive: true })
      fs.writeFileSync(path.join(dir, "agent.json"), configRaw, "utf-8")
    }

    makeBundle("zeta", JSON.stringify({
      enabled: true,
      vault: { email: "zeta@ouro.bot", serverUrl: "https://vault.ouro.bot" },
    }))
    makeBundle("alpha", JSON.stringify({
      enabled: true,
      vault: { email: "alpha@ouro.bot", serverUrl: "https://vault.ouro.bot" },
    }))
    makeBundle("disabled", JSON.stringify({ enabled: false }))
    makeBundle("broken", "{")
    fs.mkdirSync(path.join(tmpBundlesRoot, "scratch"), { recursive: true })

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("fs", async () => {
      const actual = await vi.importActual<typeof import("fs")>("fs")
      return { ...actual }
    })
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => tmpBundlesRoot,
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

    const { createDefaultOuroCliDeps, runOuroCli } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")
    const writeStdout = vi.fn()
    const result = await runOuroCli([], {
      ...deps,
      writeStdout,
      startChat: undefined,
    })

    expect(result).toContain("who do you want to talk to?")
    expect(result).toContain("alpha")
    expect(result).toContain("zeta")
    expect(result.indexOf("alpha")).toBeLessThan(result.indexOf("zeta"))
    expect(writeStdout).toHaveBeenCalledTimes(1)
  })

  it("default discovery returns empty list when bundle directory read fails", async () => {
    vi.resetModules()

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("fs", () => ({
      existsSync: vi.fn(() => false),
      unlinkSync: vi.fn(),
      readFileSync: vi.fn(() => JSON.stringify({ enabled: true })),
      readdirSync: vi.fn(() => {
        throw new Error("read failed")
      }),
    }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

    expect(deps.listDiscoveredAgents!()).toEqual([])
    expect(deps.listHomeAgents!()).toEqual([])
  })

  it("default deps include startChat function", async () => {
    vi.resetModules()

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("fs", () => ({ existsSync: vi.fn(() => false), unlinkSync: vi.fn() }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

    expect(typeof deps.startChat).toBe("function")
  })

  it("falls back to internal discovery when deps.listDiscoveredAgents is explicitly undefined", async () => {
    vi.resetModules()

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("fs", () => ({
      existsSync: vi.fn(() => false),
      unlinkSync: vi.fn(),
      readFileSync: vi.fn(() => JSON.stringify({ enabled: true })),
      readdirSync: vi.fn(() => {
        throw new Error("read failed")
      }),
    }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

    const { runOuroCli } = await import("../../../heart/daemon/daemon-cli")
    const sendCommand = vi.fn(async () => ({ ok: true, message: "hatch started" }))
    await runOuroCli([], {
      socketPath: "/tmp/daemon.sock",
      sendCommand,
      startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
      writeStdout: vi.fn(),
      checkSocketAlive: vi.fn(async () => true),
      cleanupStaleSocket: vi.fn(),
      fallbackPendingMessage: vi.fn(() => "/tmp/pending.jsonl"),

      listDiscoveredAgents: undefined,
    })

    expect(sendCommand).toHaveBeenCalledWith(
      "/tmp/daemon.sock",
      expect.objectContaining({ kind: "hatch.start" }),
    )
  })

  it("wires default startup health and daemon-log helpers into the CLI deps", async () => {
    vi.resetModules()

    const readHealth = vi.fn(() => ({
      status: "healthy",
      mode: "normal",
      pid: 123,
      startedAt: "2026-04-10T05:02:36.000Z",
      uptimeSeconds: 1,
      safeMode: null,
      degraded: [],
      agents: {},
      habits: {},
    }))
    const discoverLogFiles = vi.fn(() => ["/tmp/daemon.ndjson"])
    const readLastLines = vi.fn(() => ['{"level":"warn","component":"daemon","event":"daemon.startup","message":"socket lost"}'])
    const formatLogLine = vi.fn((line: string) => `formatted:${line}`)
    const tailLogs = vi.fn(() => vi.fn())
    const statSync = vi.fn(() => ({ mtimeMs: 4242 }))

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("fs", async () => {
      const actual = await vi.importActual<typeof import("fs")>("fs")
      return {
        ...actual,
        statSync,
        existsSync: vi.fn(() => false),
        unlinkSync: vi.fn(),
        readdirSync: vi.fn(() => []),
      }
    })
    vi.doMock("../../../heart/daemon/daemon-health", () => ({
      getDefaultHealthPath: () => "/tmp/daemon-health.json",
      readHealth,
    }))
    vi.doMock("../../../heart/daemon/log-tailer", () => ({
      discoverLogFiles,
      readLastLines,
      formatLogLine,
      tailLogs,
    }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

    expect(deps.healthFilePath).toBe("/tmp/daemon-health.json")
    expect(deps.readHealthState?.("/tmp/daemon-health.json")).toEqual(expect.objectContaining({
      pid: 123,
      status: "healthy",
    }))
    expect(deps.readHealthUpdatedAt?.("/tmp/daemon-health.json")).toBe(4242)
    expect(deps.readRecentDaemonLogLines?.(5)).toEqual([
      'formatted:{"level":"warn","component":"daemon","event":"daemon.startup","message":"socket lost"}',
    ])
    expect(deps.startupPollIntervalMs).toBe(250)
    expect(deps.startupStabilityWindowMs).toBe(1_500)
    expect(deps.startupTimeoutMs).toBe(60_000)
    expect(deps.startupRetryLimit).toBe(1)
    expect(typeof deps.tailLogs).toBe("function")
    expect(deps.tailLogs?.({ follow: true })).toEqual(expect.any(Function))
    expect(tailLogs).toHaveBeenCalledWith({ follow: true })
    const originalExitCode = process.exitCode
    try {
      process.exitCode = undefined
      deps.setExitCode?.(2)
      expect(process.exitCode).toBe(2)
      deps.setExitCode?.(1)
      expect(process.exitCode).toBe(2)
    } finally {
      process.exitCode = originalExitCode
    }
    await expect(deps.sleep?.(0)).resolves.toBeUndefined()
  })

  it("returns null for health mtime when the health file cannot be stat'ed", async () => {
    vi.resetModules()

    vi.doMock("net", () => ({ createConnection: vi.fn() }))
    vi.doMock("child_process", () => ({ spawn: vi.fn() }))
    vi.doMock("fs", async () => {
      const actual = await vi.importActual<typeof import("fs")>("fs")
      return {
        ...actual,
        statSync: vi.fn(() => {
          throw new Error("missing")
        }),
        existsSync: vi.fn(() => false),
        unlinkSync: vi.fn(),
        readdirSync: vi.fn(() => []),
      }
    })
    vi.doMock("../../../heart/daemon/daemon-health", () => ({
      getDefaultHealthPath: () => "/tmp/daemon-health.json",
      readHealth: vi.fn(() => null),
    }))
    vi.doMock("../../../heart/daemon/log-tailer", () => ({
      discoverLogFiles: vi.fn(() => []),
      readLastLines: vi.fn(() => []),
      formatLogLine: vi.fn((line: string) => line),
    }))
    vi.doMock("../../../heart/identity", () => ({
      getRepoRoot: () => "/mock/repo",
      getAgentBundlesRoot: () => "/mock/AgentBundles",
      getAgentDaemonLogsDir: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logs",
      getAgentDaemonLoggingConfigPath: () => "/tmp/AgentBundles/slugger.ouro/state/daemon/logging.json",
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

    const { createDefaultOuroCliDeps } = await import("../../../heart/daemon/daemon-cli")
    const deps = createDefaultOuroCliDeps("/tmp/daemon.sock")

    expect(deps.readHealthUpdatedAt?.("/tmp/daemon-health.json")).toBeNull()
  })
})
