import { describe, expect, it, onTestFinished, vi } from "vitest"

import { runOuroCli } from "../../../heart/daemon/daemon-cli"
import { PIN_MAX_AGE_MS, runSelfUpdate, type SelfUpdateDeps } from "../../../heart/versioning/self-update"
import { createDefaultSelfUpdateDeps, releaseSourceDeps } from "../../../heart/versioning/self-update-defaults"
import { sendDaemonCommand } from "../../../heart/daemon/socket-client"
import { requestPrivateTurnDecision } from "../../../heart/private-runtime"
import { drainPending, getPrivateRuntimePendingDir, hasPendingMessages } from "../../../mind/pending"
import { createHash } from "crypto"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { commandFailure, GITHUB_DOWNLOAD_BASE, GITHUB_RELEASES_API, installRelease, lookupLatestRelease, type ReleaseLookup, type ReleaseSourceDeps } from "../../../heart/versioning/release-sources"
import { formatUpdateStatusLine, type SelfUpdateState } from "../../../heart/versioning/update-state"
import type { VersionIntent } from "../../../heart/versioning/version-intent"

vi.mock("../../../heart/daemon/socket-client", async importOriginal => ({
  ...await importOriginal<typeof import("../../../heart/daemon/socket-client")>(),
  sendDaemonCommand: vi.fn(),
}))

const NOW = Date.parse("2026-10-11T12:00:00.000Z")

type CommandDone = (error: Error | null, stdout: string, stderr: string) => void
const runCommand = vi.hoisted(() => vi.fn<(file: string, args: string[], options: { timeout: number }, done: CommandDone) => void>())
vi.mock("child_process", async (original) => ({ ...await original<typeof import("child_process")>(), execFile: runCommand }))

function lookup(latest: string | null, extra: Partial<ReleaseLookup> = {}): ReleaseLookup {
  return {
    latestVersion: latest,
    answers: latest
      ? [{ source: "github", version: latest, tarballUrl: `https://example.test/${latest}.tgz` }, { source: "npmjs", error: "socket closed" }]
      : [{ source: "npmjs", error: "socket closed" }, { source: "github", error: "HTTP 503" }],
    ...extra,
  }
}

/** A machine whose CurrentVersion, intent and state live in memory. */
function machine(options: {
  current?: string | null
  intent?: VersionIntent | null
  state?: SelfUpdateState | null
  latest?: string | null
  daemonRunning?: boolean
  daemonVersion?: string | null
  devMode?: boolean
  locked?: boolean
} = {}) {
  let current = options.current === undefined ? "0.1.0-alpha.805" : options.current
  let intent = options.intent ?? null
  let state = options.state ?? null
  const release = vi.fn()
  const deps: SelfUpdateDeps = {
    now: () => NOW,
    getCurrentVersion: () => current,
    readIntent: () => intent,
    writeIntent: vi.fn((next: VersionIntent | null) => { intent = next }),
    readState: () => state,
    writeState: vi.fn((next: SelfUpdateState) => { state = next }),
    lookupLatest: vi.fn(async () => lookup(options.latest === undefined ? "0.1.0-alpha.896" : options.latest)),
    install: vi.fn(async () => "github" as const),
    validate: vi.fn(() => ({ ok: true })),
    smokeTest: vi.fn(async () => ({ ok: true as const })),
    activate: vi.fn((version: string) => { current = version }),
    isDaemonRunning: vi.fn(async () => options.daemonRunning ?? Boolean(options.daemonVersion)),
    runningDaemonVersion: vi.fn(async () => options.daemonVersion ?? null),
    restartDaemon: vi.fn(async () => ({ ok: true })),
    isDevMode: () => options.devMode ?? false,
    acquireLock: () => (options.locked ? null : release),
  }
  return { deps, release, get state() { return state }, get intent() { return intent }, get current() { return current } }
}

function unattendedPass(deps: SelfUpdateDeps, output: string[], setExitCode?: (code: number) => void) {
  return runOuroCli(["self-update", "--unattended"], {
    socketPath: "/fake/daemon.sock", sendCommand: vi.fn(), startDaemonProcess: vi.fn(),
    checkSocketAlive: vi.fn(), cleanupStaleSocket: vi.fn(), fallbackPendingMessage: vi.fn(),
    runSelfUpdate: () => runSelfUpdate(deps), setExitCode, writeStdout: line => output.push(line),
  })
}

/** Keep the real staging and child-error handling; only the npm processes and download are simulated. */
function simulateInstalls(deps: SelfUpdateDeps, failedSource?: number, download?: ReleaseSourceDeps["download"]) {
  const cliHome = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-install-"))
  onTestFinished(() => {
    runCommand.mockReset()
    fs.rmSync(cliHome, { recursive: true, force: true })
  })
  deps.install = (version, found, beforeNpm, beforeUnpack) => installRelease(version, found, cliHome, {
    beforeNpm, beforeUnpack, execFile: releaseSourceDeps.execFile, download,
  })
  let index = 0
  runCommand.mockImplementation((_file, _args, _options, done) => {
    const stopped = index++ !== failedSource
    const error = Object.assign(new Error("Command failed"), { killed: stopped, code: stopped ? null : 1, signal: stopped ? "SIGTERM" : null })
    done(error, "", "npm error code ETIMEDOUT\nwas stopped after 600 s without finishing")
  })
}

describe("runSelfUpdate", () => {
  it("wakes the local agent once at a day, even when each check brings a different installed release", async () => {
    const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-updater-"))
    try {
      const root = path.join(homeDir, "AgentBundles", "caretaker.ouro")
      const pending = getPrivateRuntimePendingDir("caretaker", root)
      fs.mkdirSync(root, { recursive: true })
      fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ sync: { enabled: true } }))
      const socketPath = path.join(homeDir, "test.sock")
      const local = createDefaultSelfUpdateDeps({ homeDir, socketPath })
      const wake = vi.mocked(sendDaemonCommand).mockReset().mockResolvedValue({ ok: true, data: { decision: { executable: true } } })
      const m = machine({ daemonRunning: true, daemonVersion: "0.1.0-alpha.804" })
      const MB = 1024 * 1024
      const day = 24 * 60 * 60 * 1000
      let now = NOW
      let latest = "0.1.0-alpha.896"
      let free = 300
      const deps: SelfUpdateDeps = {
        ...local, ...m.deps, readState: local.readState, writeState: local.writeState,
        now: () => now, lookupLatest: async () => lookup(latest), isInstalled: () => true,
        memory: () => ({ availableBytes: free * MB, floorBytes: 250 * MB }), sleep: async () => {},
      }
      await runSelfUpdate(deps)
      now += day - 1
      latest = "0.1.0-alpha.917"
      const before = await runSelfUpdate(deps)
      expect(formatUpdateStatusLine(before.state!, { now, macUpdates: null })).not.toContain("needs attention")
      expect(drainPending(pending)).toEqual([])
      expect(wake).not.toHaveBeenCalled()
      now++
      latest = "0.1.0-alpha.918"
      const overdue = await runSelfUpdate(deps)
      expect(wake).toHaveBeenCalledWith(socketPath, expect.objectContaining({ kind: "private.wake", agent: "caretaker" }))
      expect(overdue.state).toMatchObject({ deferredSince: new Date(NOW).toISOString(), notifiedAgent: "caretaker", consecutiveFailures: 0 })
      expect(formatUpdateStatusLine(overdue.state!, { now, macUpdates: null })).toMatch(/needs attention: 0.1.0-alpha.918 waits.*ouro update 0.1.0-alpha.918/)
      expect(drainPending(pending)).toMatchObject([{ content: expect.stringMatching(/running 0.1.0-alpha.804, waiting for 0.1.0-alpha.918.*300 MB.*ouro update 0.1.0-alpha.918/) }])
      now += day
      latest = "0.1.0-alpha.930"
      await runSelfUpdate(deps)
      expect(drainPending(pending)).toEqual([])
      expect(wake).toHaveBeenCalledOnce()
      free = 420
      expect((await runSelfUpdate(deps)).outcome).toBe("updated")
      expect(deps.readState()?.deferredSince).toBeUndefined()
    } finally {
      fs.rmSync(homeDir, { recursive: true, force: true })
    }
  })

  it("retries only the wake after a refusal, policy denial or failed dispatch, even across a lookup outage", async () => {
    const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-wake-"))
    try {
      const root = path.join(homeDir, "AgentBundles", "caretaker.ouro")
      const pending = getPrivateRuntimePendingDir("caretaker", root)
      fs.mkdirSync(root, { recursive: true })
      fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ sync: { enabled: true } }))
      const local = createDefaultSelfUpdateDeps({ homeDir, socketPath: path.join(homeDir, "test.sock") })
      const m = machine()
      let now = NOW
      const deps: SelfUpdateDeps = {
        ...local, ...m.deps, readState: local.readState, writeState: local.writeState,
        now: () => now, diskSpace: () => ({ freeBytes: 0, neededBytes: 1 }),
      }
      let dispatches = 0
      const wake = vi.mocked(sendDaemonCommand).mockReset()
        .mockResolvedValueOnce({ ok: false, error: "agent unavailable" })
        .mockResolvedValueOnce({ ok: true, message: "denied", data: { decision: { executable: false } } })
        .mockImplementation(async (_socket, command) => {
          if (command.kind !== "private.wake") throw new Error("expected a private wake")
          const decision = await requestPrivateTurnDecision({
            ...command, origin: "daemon.private.wake", providerLane: "inner", reason: command.reason!,
            triggerSource: command.triggerSource!, originRefs: command.originRefs!, budgetClass: command.budgetClass!,
          }, {
            ledgerPath: path.join(homeDir, "decisions.jsonl"),
            resolveProviderLane: () => ({ lane: "inner", provider: "fake", model: "test", source: "agent.json" }),
          })
          if (decision.executable && ++dispatches === 1) throw new Error("dispatch failed")
          return { ok: true, data: { decision } }
        })
      await runSelfUpdate(deps)
      now += 86_400_000
      await runSelfUpdate(deps)
      expect(local.readState()?.noticeError).toContain("agent unavailable")
      expect(formatUpdateStatusLine(local.readState(), { now, macUpdates: null })).toContain("note queued for caretaker, wake failed: agent unavailable; retrying the wake next pass")
      expect(hasPendingMessages(pending)).toBe(true)
      now++
      await runSelfUpdate(deps)
      expect(local.readState()?.noticeError).toContain("denied")
      expect(drainPending(pending)).toMatchObject([{ from: "ouro-self-update", packetId: `self-update:${new Date(NOW).toISOString()}` }])
      now++
      await runSelfUpdate(deps)
      expect(local.readState()?.noticeError).toContain("dispatch failed")
      vi.mocked(deps.lookupLatest).mockResolvedValueOnce(lookup(null))
      now++
      await runSelfUpdate(deps)
      expect(local.readState()?.noticeError).toBeUndefined()
      expect(dispatches).toBe(2)
      now++
      await runSelfUpdate(deps)
      expect(wake).toHaveBeenCalledTimes(4)
      expect(drainPending(pending)).toEqual([])
    } finally {
      fs.rmSync(homeDir, { recursive: true, force: true })
    }
  })

  it("retries a failed notice without losing the clock during a lookup outage or an install shortage", async () => {
    const m = machine()
    m.deps.memory = () => ({ availableBytes: 0, floorBytes: 250 * 1024 * 1024 })
    m.deps.notifyDeferred = vi.fn(() => "caretaker").mockImplementationOnce(() => { throw new Error("no local agent") })
    await runSelfUpdate(m.deps)
    m.deps.now = () => NOW + 86_400_000
    vi.mocked(m.deps.lookupLatest).mockResolvedValueOnce(lookup(null))
    await runSelfUpdate(m.deps)
    expect(m.deps.notifyDeferred).not.toHaveBeenCalled()
    await runSelfUpdate(m.deps)
    expect(formatUpdateStatusLine(m.state, { now: m.deps.now(), macUpdates: null })).toContain("agent notice failed: no local agent")
    await runSelfUpdate(m.deps)
    expect(m.state?.notifiedAgent).toBe("caretaker")
    expect(m.deps.notifyDeferred).toHaveBeenLastCalledWith(expect.stringContaining("below the 250 MB floor"), new Date(NOW).toISOString())
  })

  it("lets the woken agent run the suggested retry and keeps the newer pass's result", async () => {
    const m = machine()
    let busy = false
    m.deps.acquireLock = () => {
      if (busy) return null
      busy = true
      return () => { busy = false }
    }
    m.deps.memory = () => ({ availableBytes: 1, floorBytes: 2 })
    m.deps.notifyDeferred = () => "caretaker"
    await runSelfUpdate(m.deps)
    m.deps.now = () => NOW + 86_400_000
    let retry
    m.deps.wakeDeferred = async () => {
      m.deps.now = () => NOW + 86_401_000
      m.deps.memory = () => null
      retry = await runSelfUpdate(m.deps)
    }
    await runSelfUpdate(m.deps)
    expect(retry).toMatchObject({ outcome: "updated" })
    expect(m.state?.outcome).toBe("updated")
    expect(busy).toBe(false)
  })

  it.each(["lease refused", "turn running", "late claim"])("checks whether the worker took the note after claiming execution: %s", async phase => {
    const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-wake-timeout-"))
    const root = path.join(homeDir, "AgentBundles", "caretaker.ouro")
    fs.mkdirSync(root, { recursive: true })
    fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ sync: { enabled: true } }))
    const local = createDefaultSelfUpdateDeps({ homeDir, socketPath: path.join(homeDir, "test.sock") })
    const m = machine()
    let now = NOW
    let busy = false
    const deps: SelfUpdateDeps = {
      ...m.deps, readState: local.readState, writeState: local.writeState, notifyDeferred: local.notifyDeferred, wakeDeferred: local.wakeDeferred,
      acquireLock: () => busy ? null : m.release,
      now: () => now, diskSpace: () => ({ freeBytes: 0, neededBytes: 1 }),
    }
    const wake = vi.mocked(sendDaemonCommand).mockReset().mockImplementation(async (_socket, command) => {
      if (command.kind !== "private.wake") throw new Error("expected a private wake")
      const decision = await requestPrivateTurnDecision({
        ...command, origin: "daemon.private.wake", providerLane: "inner", reason: command.reason!,
        triggerSource: command.triggerSource!, originRefs: command.originRefs!, budgetClass: command.budgetClass!,
      }, {
        bundlesRoot: path.join(homeDir, "AgentBundles"),
        resolveProviderLane: () => ({ lane: "inner", provider: "fake", model: "test", source: "agent.json" }),
      })
      const executions = path.join(root, "state", "private-runtime", "executions")
      fs.mkdirSync(executions, { recursive: true })
      fs.writeFileSync(path.join(executions, `${decision.receiptId}.json`), JSON.stringify({ receiptId: decision.receiptId, idempotencyKey: decision.idempotencyKey, requestFingerprint: decision.requestFingerprint }))
      if (phase === "lease refused" && now === NOW + 86_400_000) return { ok: false, error: "lease refused" }
      if (phase === "late claim") throw new Error("dispatch timed out")
      expect(drainPending(getPrivateRuntimePendingDir("caretaker", root))).toHaveLength(1)
      if (phase === "lease refused") return { ok: true, data: { decision } }
      busy = true
      throw new Error("dispatch timed out")
    })
    await runSelfUpdate(deps)
    now += 86_400_000
    const first = await runSelfUpdate(deps)
    if (phase === "lease refused") expect(first.state?.noticeError).toContain("lease refused")
    else if (phase === "late claim") {
      expect(first.state?.noticeError).toContain("dispatch timed out")
      expect(drainPending(getPrivateRuntimePendingDir("caretaker", root))).toHaveLength(1)
    } else expect(first.state?.noticeWoken).toBe(true)
    expect(local.readState()?.noticeWoken).toBeUndefined()
    busy = false
    now += 3_600_000
    await runSelfUpdate(deps)
    expect(wake).toHaveBeenCalledTimes(phase === "lease refused" ? 2 : 1)
    expect(local.readState()?.noticeWoken).toBe(true)
    expect(local.readState()?.noticeError).toBeUndefined()
  })

  it("carries the last known wait from older records without sending raw installer output to an agent", async () => {
    const state: SelfUpdateState = {
      schemaVersion: 1, lastRunAt: new Date(NOW - 86_400_000).toISOString(), currentVersion: "0.1.0-alpha.805",
      outcome: "deferred", failedVersions: [], consecutiveFailures: 0,
    }
    const m = machine({ state })
    m.deps.notifyDeferred = vi.fn(() => "caretaker")
    vi.mocked(m.deps.install).mockRejectedValue(new Error("npm: mirror.example.test"))
    await runSelfUpdate(m.deps)
    expect(m.deps.notifyDeferred).toHaveBeenCalledWith(expect.stringContaining("installation failed; see `ouro status`"), state.lastRunAt)
    expect(m.deps.notifyDeferred).not.toHaveBeenCalledWith(expect.stringContaining("mirror.example.test"), expect.anything())
    const unserved = machine({ state })
    unserved.deps.notifyDeferred = vi.fn(() => "caretaker")
    vi.mocked(unserved.deps.install).mockRejectedValue(new Error("npm error code ETARGET"))
    await runSelfUpdate(unserved.deps)
    expect(unserved.deps.notifyDeferred).toHaveBeenCalledWith(expect.stringMatching(/release not served yet.*ouro self-update/), state.lastRunAt)
    const recovered = machine({ state: { ...state, outcome: "current" } })
    vi.mocked(recovered.deps.install).mockRejectedValue(new Error("install failed"))
    await runSelfUpdate(recovered.deps)
    expect(recovered.state?.deferredSince).toBe(new Date(NOW).toISOString())
  })

  it("uses the smaller budget only for a direct restart, checks again after smoke, and never spends the floor", async () => {
    const MB = 1024 * 1024
    const m = machine({ daemonRunning: true })
    let free = 329
    m.deps.memory = () => ({ availableBytes: free * MB, floorBytes: 250 * MB })
    m.deps.directRestart = true
    m.deps.isInstalled = () => true
    m.deps.sleep = async () => {}
    expect((await runSelfUpdate(m.deps)).outcome).toBe("deferred")
    expect(m.deps.smokeTest).not.toHaveBeenCalled()
    free = 333
    vi.mocked(m.deps.smokeTest).mockImplementationOnce(async () => { free = 249; return { ok: true } })
    expect((await runSelfUpdate(m.deps)).outcome).toBe("deferred")
    expect(m.deps.activate).not.toHaveBeenCalled()
    expect(m.deps.restartDaemon).not.toHaveBeenCalled()
    free = 333
    expect((await runSelfUpdate(m.deps)).outcome).toBe("updated")
    expect(m.deps.restartDaemon).toHaveBeenCalledWith("0.1.0-alpha.896")
  })

  it("never bypasses the restart guard to finish an interrupted activation", async () => {
    const m = machine({ latest: "0.1.0-alpha.805", daemonRunning: true, daemonVersion: "0.1.0-alpha.804" })
    m.deps.memory = () => ({ availableBytes: 1, floorBytes: 250 * 1024 * 1024 })
    m.deps.sleep = async () => {}
    expect((await runSelfUpdate(m.deps)).outcome).toBe("deferred")
    expect(m.deps.restartDaemon).not.toHaveBeenCalled()
  })

  it("selects an exact installed update under the same lock and checks, with no lookup, download or downgrade", async () => {
    const m = machine({ daemonRunning: true, daemonVersion: "0.1.0-alpha.806" })
    const target = "0.1.0-alpha.900"
    m.deps.isInstalled = version => version !== "0.1.0-alpha.999"
    expect((await runSelfUpdate(m.deps, "0.1.0-alpha.999")).summary).toContain("ouro version")
    expect((await runSelfUpdate(m.deps, "0.1.0-alpha.805")).summary).toContain("ouro rollback")
    expect(m.deps.writeIntent).not.toHaveBeenCalled()
    vi.mocked(m.deps.runningDaemonVersion).mockResolvedValueOnce("unknown")
    m.deps.pruneAfterUpdate = vi.fn()
    expect((await runSelfUpdate(m.deps, target)).outcome).toBe("updated")
    expect(m.deps.lookupLatest).not.toHaveBeenCalled()
    expect(m.deps.install).not.toHaveBeenCalled()
    expect(m.deps.smokeTest).toHaveBeenCalledWith(target)
    expect(m.deps.restartDaemon).toHaveBeenCalledWith(target)
    expect(m.intent).toMatchObject({ mode: "latest", targetVersion: target })
    expect(m.current).toBe(target)
    expect(m.deps.pruneAfterUpdate).toHaveBeenCalledOnce()
    await runSelfUpdate(m.deps, target)
    expect(m.deps.activate).toHaveBeenCalledOnce()
    expect((await runSelfUpdate(machine({ locked: true }).deps, target)).outcome).toBe("busy")
  })

  it("restores a working daemon, not the failing target, when the link was already ahead", async () => {
    const m = machine({ daemonRunning: true, daemonVersion: "0.1.0-alpha.804" })
    m.deps.isInstalled = () => true
    m.deps.memory = () => ({ availableBytes: 450 * 1024 * 1024, floorBytes: 250 * 1024 * 1024 })
    m.deps.pruneWaiting = vi.fn()
    vi.mocked(m.deps.restartDaemon).mockResolvedValueOnce({ ok: false })
    const result = await runSelfUpdate(m.deps, "0.1.0-alpha.805")
    expect(result.outcome).toBe("rolled-back")
    expect(m.current).toBe("0.1.0-alpha.804")
    expect(m.intent?.targetVersion).toBe(m.current)
    expect(m.deps.pruneWaiting).not.toHaveBeenCalled()
    const stopped = machine()
    stopped.deps.isInstalled = () => true
    expect((await runSelfUpdate(stopped.deps, "0.1.0-alpha.805")).outcome).toBe("updated")
    expect(stopped.deps.restartDaemon).not.toHaveBeenCalled()
  })

  it("leaves no failed switch for the launcher to replay after an activation error", async () => {
    const intent: VersionIntent = { schemaVersion: 1, mode: "pinned", targetVersion: "0.1.0-alpha.805" }
    const m = machine({ intent, devMode: true })
    m.deps.isInstalled = () => true
    vi.mocked(m.deps.activate).mockImplementation(() => { throw new Error("no room") })
    await expect(runSelfUpdate(m.deps, "0.1.0-alpha.896")).rejects.toThrow("no room")
    expect(m.intent).toEqual(intent)
    const unpinned = machine()
    unpinned.deps.activate = m.deps.activate
    await expect(runSelfUpdate(unpinned.deps)).rejects.toThrow("no room")
    expect(unpinned.intent).toBeNull()
    const first = machine({ current: null })
    first.deps.activate = m.deps.activate
    await expect(runSelfUpdate(first.deps)).rejects.toThrow("no room")
    expect(first.intent).toBeNull()
    expect(first.deps.restartDaemon).not.toHaveBeenCalled()
  })

  it("does not undo a stop during smoke or while waiting to finish an interrupted activation", async () => {
    const m = machine({ daemonRunning: true })
    vi.mocked(m.deps.smokeTest).mockImplementation(async () => {
      vi.mocked(m.deps.isDaemonRunning).mockResolvedValue(false)
      return { ok: true }
    })
    expect((await runSelfUpdate(m.deps)).summary).toContain("left stopped")
    expect(m.deps.restartDaemon).not.toHaveBeenCalled()
    const interrupted = machine({ latest: "0.1.0-alpha.805", daemonVersion: "0.1.0-alpha.804", daemonRunning: false })
    expect((await runSelfUpdate(interrupted.deps)).summary).toContain("left alone")
    expect(interrupted.deps.restartDaemon).not.toHaveBeenCalled()
  })

  it("doesn't spend the floor on a stopped daemon's smoke check", async () => {
    const MB = 1024 * 1024
    const m = machine({ daemonRunning: false })
    let free = 95
    m.deps.directRestart = true
    m.deps.memory = () => ({ availableBytes: free * MB, floorBytes: 250 * MB })
    m.deps.isInstalled = () => true
    m.deps.sleep = async () => {}
    expect((await runSelfUpdate(m.deps)).outcome).toBe("deferred")
    expect(m.deps.smokeTest).not.toHaveBeenCalled()
  })

  it("waits for room, then puts the old version back after a failed update even when memory stays low", async () => {
    const MB = 1024 * 1024
    const m = machine({ daemonRunning: true })
    let free = 400
    m.deps.memory = () => ({ availableBytes: free * MB, floorBytes: 250 * MB })
    m.deps.sleep = vi.fn(async () => {})
    vi.mocked(m.deps.restartDaemon).mockImplementationOnce(async () => { free = 190; return { ok: false } })
    const failed = await runSelfUpdate(m.deps)
    // No later pass starts a stopped daemon, so giving up here would leave the device without its agent.
    expect(m.deps.sleep).toHaveBeenCalled()
    expect(m.deps.restartDaemon).toHaveBeenLastCalledWith("0.1.0-alpha.805")
    expect(failed.outcome).toBe("rolled-back")
  })

  it("says to run a named update again when a person's pin holds the hourly passes", async () => {
    const m = machine({ daemonRunning: true, intent: { schemaVersion: 1, mode: "pinned", targetVersion: "0.1.0-alpha.805", pinnedAt: new Date(NOW).toISOString() } })
    m.deps.isInstalled = () => true
    m.deps.memory = () => ({ availableBytes: 0, floorBytes: 250 * 1024 * 1024 })
    m.deps.sleep = async () => {}
    expect((await runSelfUpdate(m.deps, "0.1.0-alpha.896")).summary).toContain("pinned, so run it again")
    expect(m.intent?.mode).toBe("pinned")
  })

  it("keeps both the daemon's and the launcher's releases during a long wait with two-version retention", async () => {
    const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-retain-"))
    try {
      const cli = path.join(homeDir, ".ouro-cli")
      const versions = path.join(cli, "versions")
      const [live, recorded, linked, oldWait, waiting] = ["801", "802", "803", "804", "805"].map(n => `0.1.0-alpha.${n}`)
      for (const v of [live, recorded, linked, oldWait, waiting]) fs.mkdirSync(path.join(versions, v), { recursive: true })
      fs.symlinkSync(path.join(versions, linked), path.join(cli, "CurrentVersion"))
      fs.writeFileSync(path.join(cli, "self-update.json"), JSON.stringify({ schemaVersion: 1, enabled: true, lean: true, keepVersions: 2, reserveMb: 0, minMemAvailableMb: 250 }))
      const m = machine({ current: linked, latest: waiting, daemonVersion: live, intent: { schemaVersion: 1, mode: "latest", targetVersion: recorded } })
      m.deps.memory = () => ({ availableBytes: 0, floorBytes: 250 * 1024 * 1024 })
      m.deps.isInstalled = () => true
      m.deps.sleep = async () => {}
      m.deps.pruneWaiting = createDefaultSelfUpdateDeps({ homeDir }).pruneWaiting
      const result = await runSelfUpdate(m.deps)
      expect(result.outcome).toBe("deferred")
      expect(fs.readdirSync(versions).sort()).toEqual([live, recorded, linked, waiting])

      m.deps.memory = () => null
      vi.mocked(m.deps.smokeTest).mockResolvedValue({ ok: false, timedOutAfterMs: 60_000 })
      for (const next of ["0.1.0-alpha.806", "0.1.0-alpha.807"]) {
        fs.mkdirSync(path.join(versions, next))
        vi.mocked(m.deps.lookupLatest).mockResolvedValueOnce(lookup(next))
        expect((await runSelfUpdate(m.deps)).outcome).toBe("check-timed-out")
        expect(fs.readdirSync(versions).sort()).toEqual([live, recorded, linked, next])
      }
      expect(m.state?.failedVersions).toEqual([])
    } finally {
      fs.rmSync(homeDir, { recursive: true, force: true })
    }
  })

  it.each(["memory", "a version check", "nothing, after a killed pass,"])("remembers the previous version when a release waiting for %s takes its place", async (waitsFor) => {
    const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-waiting-"))
    try {
      const cli = path.join(homeDir, ".ouro-cli")
      const versions = path.join(cli, "versions")
      const [previous, current, waiting] = ["804", "805", "896"].map(n => `0.1.0-alpha.${n}`)
      for (const v of [previous, current, waiting]) fs.mkdirSync(path.join(versions, v), { recursive: true })
      fs.symlinkSync(path.join(versions, current), path.join(cli, "CurrentVersion"))
      fs.symlinkSync(path.join(versions, previous), path.join(cli, "previous"))
      fs.writeFileSync(path.join(cli, "self-update.json"), JSON.stringify({ schemaVersion: 1, enabled: true, lean: true, keepVersions: 2, reserveMb: 0, minMemAvailableMb: 250 }))
      const m = machine({ current, latest: waiting, daemonRunning: true, daemonVersion: current })
      const { getCurrentVersion, activate, missingPrevious, pruneWaiting } = createDefaultSelfUpdateDeps({ homeDir })
      Object.assign(m.deps, { getCurrentVersion, activate, missingPrevious, pruneWaiting, isInstalled: () => true, sleep: async () => {} })
      if (waitsFor === "memory") m.deps.memory = () => ({ availableBytes: 0, floorBytes: 250 * 1024 * 1024 })
      if (waitsFor === "a version check") vi.mocked(m.deps.smokeTest).mockResolvedValueOnce({ ok: false, timedOutAfterMs: 60_000 })

      if (waitsFor.startsWith("nothing")) fs.rmSync(path.join(versions, previous), { recursive: true })
      else {
        expect((await runSelfUpdate(m.deps)).outcome).toBe(waitsFor === "memory" ? "deferred" : "check-timed-out")
        expect(fs.readdirSync(versions).sort()).toEqual([current, waiting])
        expect(fs.readdirSync(cli)).not.toContain("previous")
        expect(m.state?.removedPrevious).toBe(previous)
      }

      m.deps.memory = () => null
      m.deps.restartDaemon = vi.fn(async () => ({ ok: false, detail: "no answer" }))
      expect((await runSelfUpdate(m.deps)).outcome).toBe("rolled-back")
      expect(getCurrentVersion()).toBe(current)
      expect(m.state?.removedPrevious).toBe(previous)
    } finally {
      fs.rmSync(homeDir, { recursive: true, force: true })
    }
  })

  it("updates a machine with a stopped daemon and leaves the daemon stopped", async () => {
    const m = machine({ intent: { schemaVersion: 1, mode: "latest", targetVersion: "0.1.0-alpha.805" } })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("updated")
    expect(result.summary).toBe("updated 0.1.0-alpha.805 -> 0.1.0-alpha.896 via github; daemon was not running and was left stopped")
    expect(m.current).toBe("0.1.0-alpha.896")
    expect(m.intent).toEqual({ schemaVersion: 1, mode: "latest", targetVersion: "0.1.0-alpha.896" })
    expect(m.deps.restartDaemon).not.toHaveBeenCalled()
    expect(m.state).toMatchObject({ outcome: "updated", currentVersion: "0.1.0-alpha.896", latestVersion: "0.1.0-alpha.896", source: "github", consecutiveFailures: 0, failedVersions: [] })
    expect(m.release).toHaveBeenCalledTimes(1)
  })

  it("restarts a running daemon on the new version", async () => {
    const m = machine({ daemonRunning: true, current: null })

    const result = await runSelfUpdate(m.deps)

    expect(result.summary).toBe("updated unknown -> 0.1.0-alpha.896 via github; daemon restarted and healthy")
    expect(m.deps.restartDaemon).toHaveBeenCalledWith("0.1.0-alpha.896")
  })

  it("does not touch a dev-mode daemon", async () => {
    const m = machine({ daemonRunning: true, devMode: true })
    await runSelfUpdate(m.deps)
    expect(m.deps.isDaemonRunning).not.toHaveBeenCalled()
    expect(m.deps.restartDaemon).not.toHaveBeenCalled()
  })

  it("rolls back, pins the previous version and never retries a release whose daemon is unhealthy", async () => {
    const m = machine({ daemonRunning: true })
    vi.mocked(m.deps.restartDaemon).mockResolvedValueOnce({ ok: false, detail: "daemon answered with 0.1.0-alpha.805" })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("rolled-back")
    expect(result.summary).toBe("0.1.0-alpha.896 did not come up healthy (daemon answered with 0.1.0-alpha.805); rolled back to 0.1.0-alpha.805")
    expect(m.current).toBe("0.1.0-alpha.805")
    expect(m.intent).toEqual({ schemaVersion: 1, mode: "pinned", targetVersion: "0.1.0-alpha.805", pinnedAt: new Date(NOW).toISOString(), reason: "auto-rollback" })
    expect(m.deps.restartDaemon).toHaveBeenLastCalledWith("0.1.0-alpha.805")
    expect(m.state).toMatchObject({ outcome: "rolled-back", failedVersions: ["0.1.0-alpha.896"], consecutiveFailures: 1 })

    // Next hour: the same release is skipped, and the auto-rollback pin does not block a newer one.
    const again = await runSelfUpdate(m.deps)
    expect(again.outcome).toBe("rejected")
    expect(again.summary).toContain("failed its checks on this machine earlier")
    expect(m.state?.consecutiveFailures).toBe(2)

    vi.mocked(m.deps.lookupLatest).mockResolvedValueOnce(lookup("0.1.0-alpha.897"))
    const newer = await runSelfUpdate(m.deps)
    expect(newer.outcome).toBe("updated")
    expect(m.intent).toEqual({ schemaVersion: 1, mode: "latest", targetVersion: "0.1.0-alpha.897" })
    expect(m.state?.consecutiveFailures).toBe(0)
  })

  it("reports when the rolled-back daemon does not answer either", async () => {
    const m = machine({ daemonRunning: true })
    vi.mocked(m.deps.restartDaemon)
      .mockResolvedValueOnce({ ok: false })
      .mockResolvedValueOnce({ ok: false })

    const result = await runSelfUpdate(m.deps)

    expect(result.summary).toBe("0.1.0-alpha.896 did not come up healthy (no detail); rolled back to 0.1.0-alpha.805 but the daemon did not answer on it either (no detail)")
  })

  it("reports a failed health check with nothing to roll back to", async () => {
    const m = machine({ daemonRunning: true, current: null })
    vi.mocked(m.deps.restartDaemon).mockResolvedValueOnce({ ok: false, detail: "socket refused" })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("rolled-back")
    expect(result.summary).toBe("0.1.0-alpha.896 did not come up healthy (socket refused) and there is no previous version to return to")

    const bare = machine({ daemonRunning: true, current: null })
    vi.mocked(bare.deps.restartDaemon).mockResolvedValueOnce({ ok: false })
    expect((await runSelfUpdate(bare.deps)).summary).toBe("0.1.0-alpha.896 did not come up healthy (no detail) and there is no previous version to return to")
  })

  it("counts a daemon that came up on a newer release than the target as healthy, not as a failure", async () => {
    // 2026-11-27: the pass installed 1710, a newer 1711 came up while it waited, and the pass called that a failure,
    // marked 1710 failed, pinned 1704 and stopped the healthy 1711 daemon.
    const m = machine({ current: "0.1.0-alpha.1704", latest: "0.1.0-alpha.1710", daemonRunning: true })
    vi.mocked(m.deps.restartDaemon).mockResolvedValueOnce({ ok: false, detail: "daemon answered with 0.1.0-alpha.1711, expected 0.1.0-alpha.1710" })
    vi.mocked(m.deps.runningDaemonVersion).mockResolvedValue("0.1.0-alpha.1711")

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("updated")
    expect(result.summary).toBe("updated 0.1.0-alpha.1704 -> 0.1.0-alpha.1710 via github; daemon restarted and healthy on 0.1.0-alpha.1711")
    expect(m.deps.restartDaemon).toHaveBeenCalledTimes(1)
    expect(m.intent).toEqual({ schemaVersion: 1, mode: "latest", targetVersion: "0.1.0-alpha.1710" })
    expect(m.state).toMatchObject({ outcome: "updated", failedVersions: [], consecutiveFailures: 0 })
  })

  it("names the newer version a healthy restart came up on", async () => {
    const m = machine({ daemonRunning: true })
    vi.mocked(m.deps.restartDaemon).mockResolvedValueOnce({ ok: true, runningVersion: "0.1.0-alpha.897" })

    const result = await runSelfUpdate(m.deps)

    expect(result.summary).toBe("updated 0.1.0-alpha.805 -> 0.1.0-alpha.896 via github; daemon restarted and healthy on 0.1.0-alpha.897")
  })

  it("rolls back without stopping a daemon that still answers on another version", async () => {
    const m = machine({ daemonRunning: true })
    vi.mocked(m.deps.restartDaemon).mockResolvedValueOnce({ ok: false, detail: "ouro up exited 1" })
    vi.mocked(m.deps.runningDaemonVersion).mockResolvedValue("0.1.0-alpha.805")

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("rolled-back")
    expect(result.summary).toBe("0.1.0-alpha.896 did not come up healthy (ouro up exited 1); rolled back to 0.1.0-alpha.805 and left the daemon running on 0.1.0-alpha.805")
    expect(m.deps.restartDaemon).toHaveBeenCalledTimes(1)
    expect(m.current).toBe("0.1.0-alpha.805")
    expect(m.intent).toMatchObject({ mode: "pinned", targetVersion: "0.1.0-alpha.805", reason: "auto-rollback" })
    expect(m.state?.failedVersions).toEqual(["0.1.0-alpha.896"])
  })

  it("restarts on the previous version when the failed release itself is what answers", async () => {
    const m = machine({ daemonRunning: true })
    vi.mocked(m.deps.restartDaemon).mockResolvedValueOnce({ ok: false, detail: "new since the update: sense down" })
    vi.mocked(m.deps.runningDaemonVersion).mockResolvedValue("0.1.0-alpha.896")

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("rolled-back")
    expect(m.deps.restartDaemon).toHaveBeenLastCalledWith("0.1.0-alpha.805")
    expect(m.deps.restartDaemon).toHaveBeenCalledTimes(2)
  })

  it("checks the installed release again next hour when --version ran out of time", async () => {
    const latest = "0.1.0-alpha.896"
    const m = machine({ latest, daemonRunning: true })
    const installed = new Set<string>()
    m.deps.isInstalled = (version) => installed.has(version)
    vi.mocked(m.deps.install).mockImplementation(async (version) => { installed.add(version); return "github" as const })
    m.deps.smokeTest = createDefaultSelfUpdateDeps({ homeDir: "/fake" }).smokeTest
    runCommand.mockImplementationOnce((_file, _args, { timeout }, done) => {
      setTimeout(() => done(Object.assign(new Error("Command failed"), { killed: true, code: null, signal: "SIGTERM" }), "", ""), timeout)
    }).mockImplementationOnce((_file, _args, _options, done) => done(null, latest, ""))

    const output: string[] = []
    vi.useFakeTimers({ now: NOW })
    try {
      m.deps.now = () => Date.now()
      const first = unattendedPass(m.deps, output)
      await vi.advanceTimersByTimeAsync(60_000)
      await first
      expect(output).toEqual([expect.stringMatching(/^self-update: check-timed-out: .*next pass/)])
      expect(m.state).toMatchObject({ outcome: "check-timed-out", currentVersion: "0.1.0-alpha.805", latestVersion: latest, waitingInstalled: true, failedVersions: [], consecutiveFailures: 1 })
      expect(m.deps.activate).not.toHaveBeenCalled()
      expect(m.deps.restartDaemon).not.toHaveBeenCalled()
      expect(m.intent).toBeNull()

      vi.setSystemTime(NOW + 3_600_000)
      await unattendedPass(m.deps, output)
      expect(output[1]).toMatch(/^self-update: updated: /)
      expect(m.deps.install).toHaveBeenCalledTimes(1)
      expect(m.deps.validate).toHaveBeenCalledTimes(2)
      expect(m.deps.restartDaemon).toHaveBeenCalledWith(latest)
      expect(m.state).toMatchObject({ outcome: "updated", currentVersion: latest, failedVersions: [], consecutiveFailures: 0 })
      if (process.env.GITHUB_ACTIONS) process.stdout.write(`${output.join("\n")}\n`)
    } finally {
      vi.useRealTimers()
    }
  })

  it("does not select a first release when its check times out", async () => {
    const m = machine({ current: null })
    vi.mocked(m.deps.smokeTest).mockResolvedValueOnce({ ok: false, timedOutAfterMs: 60_000 })
    const result = await runSelfUpdate(m.deps)
    expect(result.summary).toContain("no version was activated")
    expect(m.current).toBeNull()
    expect(m.intent).toBeNull()
  })

  it("preserves an existing wait through a timeout and names the retry for a pinned machine", async () => {
    const target = "0.1.0-alpha.896"
    const since = new Date(NOW - 86_400_000).toISOString()
    const m = machine({
      intent: { schemaVersion: 1, mode: "pinned", targetVersion: "0.1.0-alpha.805", pinnedAt: new Date(NOW).toISOString() },
      state: { schemaVersion: 1, lastRunAt: since, outcome: "deferred", currentVersion: "0.1.0-alpha.805", deferredSince: since, failedVersions: [], consecutiveFailures: 0 },
    })
    m.deps.isInstalled = () => true
    m.deps.notifyDeferred = vi.fn(() => "caretaker")
    vi.mocked(m.deps.smokeTest).mockResolvedValueOnce({ ok: false, timedOutAfterMs: 60_000 })
    const { summary } = await runSelfUpdate(m.deps, target)
    expect(summary).toContain(`ouro update ${target}`)
    expect(summary).not.toContain("next pass")
    expect(m.intent?.mode).toBe("pinned")
    expect(m.state).toMatchObject({ deferredSince: since, notifiedAgent: "caretaker", failedVersions: [] })
    expect(formatUpdateStatusLine(m.state, { now: NOW, macUpdates: null })).toContain(`retry: \`ouro update ${target}\``)
    expect(m.deps.notifyDeferred).toHaveBeenCalledWith(expect.stringContaining("--version check timed out"), since)
    expect(m.deps.install).not.toHaveBeenCalled()
  })

  it.each([
    { killed: false, code: 1 },
    { killed: true, code: 1 },
    { killed: false, code: null, signal: "SIGTERM" },
  ])("does not mistake an exit or an external stop for a deadline (%j)", async (exit) => {
    const m = machine()
    m.deps.smokeTest = createDefaultSelfUpdateDeps({ homeDir: "/fake" }).smokeTest
    runCommand.mockImplementationOnce((_file, _args, _options, done) => {
      done(Object.assign(new Error("Command failed"), exit), "", "was stopped after 60 s without finishing")
    })
    expect((await runSelfUpdate(m.deps)).outcome).toBe("rejected")
    expect(m.state?.failedVersions).toEqual(["0.1.0-alpha.896"])
    expect((await runSelfUpdate(m.deps)).summary).toContain("until a newer release")
    expect(m.deps.install).toHaveBeenCalledTimes(1)
    expect(m.deps.validate).toHaveBeenCalledTimes(1)
    expect(m.deps.activate).not.toHaveBeenCalled()
  })

  it("rejects a release that fails its smoke test without activating it", async () => {
    const m = machine()
    vi.mocked(m.deps.smokeTest).mockResolvedValueOnce({ ok: false, detail: "--version printed \"boom\"" })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("rejected")
    expect(result.summary).toBe("0.1.0-alpha.896 failed its pre-activation check: --version printed \"boom\"; staying on 0.1.0-alpha.805")
    expect(m.deps.activate).not.toHaveBeenCalled()
    expect(m.state?.failedVersions).toEqual(["0.1.0-alpha.896"])
    expect((await runSelfUpdate(m.deps)).outcome).toBe("rejected")
    expect(m.deps.smokeTest).toHaveBeenCalledTimes(1)
  })

  it("rejects a release that fails payload validation without running it", async () => {
    const m = machine()
    vi.mocked(m.deps.validate).mockReturnValueOnce({ ok: false })

    const result = await runSelfUpdate(m.deps)

    expect(result.summary).toContain("failed its pre-activation check: no detail")
    expect(m.deps.smokeTest).not.toHaveBeenCalled()
  })

  it("records an install failure without marking the release as bad", async () => {
    const m = machine()
    vi.mocked(m.deps.install).mockRejectedValueOnce(new Error("could not install 0.1.0-alpha.896 from any source"))

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("install-failed")
    expect(m.state).toMatchObject({ failedVersions: [], detail: "could not install 0.1.0-alpha.896 from any source" })
  })

  it("retries an install after every source times out and keeps the active release until success", async () => {
    const latest = "0.1.0-alpha.896"
    const m = machine({ daemonRunning: true, latest })
    const output: string[] = []
    const exit = vi.fn()
    m.deps.lookupLatest = async () => lookup(latest, { answers: [{ source: "npmjs", version: latest }] })
    simulateInstalls(m.deps)
    let now = NOW
    m.deps.now = () => now
    for (const attempt of [1, 2, 3]) {
      await unattendedPass(m.deps, output, exit)
      expect(output.at(-1)).toMatch(/^self-update: install-timed-out: .*staying on 0\.1\.0-alpha\.805/)
      expect(m.state).toMatchObject({
        currentVersion: "0.1.0-alpha.805", latestVersion: latest, consecutiveFailures: attempt,
        failedVersions: [], deferredSince: new Date(NOW).toISOString(),
      })
      expect(m.state?.detail).toMatch(/npm-registry: .*stopped after 600 s.*npmjs: .*stopped after 600 s/)
      expect(m.deps.activate).not.toHaveBeenCalled()
      expect(m.deps.restartDaemon).not.toHaveBeenCalled()
      expect(m.intent).toBeNull()
      now += 3_600_000
    }
    runCommand.mockImplementationOnce((_file, _args, _options, done) => done(null, "", ""))
    await unattendedPass(m.deps, output, exit)
    expect(exit.mock.calls).toEqual([[1], [1], [1]])
    expect(m.state).toMatchObject({ outcome: "updated", currentVersion: latest, consecutiveFailures: 0, failedVersions: [] })
    expect(m.state?.deferredSince).toBeUndefined()
    if (process.env.GITHUB_ACTIONS) process.stdout.write(`${output[0]}\n${output.at(-1)}\n`)
  })

  it.each([
    ["1", "npm error code ETIMEDOUT\nnpm error path /private/path", ["self-update attempt failed: npm-registry: ETIMEDOUT\n"]],
    ["1", "npm error code ETARGET", ["self-update attempt missing: npm-registry: ETARGET\n"]],
    ["1", "npm ERR! code EACCES\nnpm ERR! path /private/path\nnpm ERR! one\nnpm ERR! two\nnpm ERR! three\nnpm ERR! four", ["self-update attempt failed: npm-registry: EACCES\n"]],
    ["1", "permission denied: /private/path", ["self-update attempt failed: npm-registry\n"]],
    [undefined, "npm error code ETIMEDOUT", []],
  ] as const)("reports a completed npm error to the watchdog before waiting on the next source (%#)", async (unattended, message, expected) => {
    const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-attempt-"))
    vi.stubEnv("OURO_UNATTENDED", unattended)
    const stderr = vi.spyOn(process.stderr, "write").mockReturnValue(true)
    const metadata = vi.spyOn(releaseSourceDeps, "fetchJson").mockRejectedValue(new DOMException("deadline", "TimeoutError"))
    try {
      const version = "0.1.0-alpha.896"
      const install = createDefaultSelfUpdateDeps({ homeDir }).install
      let beforeRetry: string[] = []
      runCommand.mockImplementationOnce((_cmd, _args, _opts, done) => {
        done(Object.assign(new Error("npm failed"), { code: 1 }), "", message)
      }).mockImplementationOnce((_cmd, _args, _opts, done) => {
        beforeRetry = stderr.mock.calls.map(([line]) => String(line))
        done(null, "", "")
      })
      await expect(install(version, { latestVersion: version, answers: [] }, () => {}, () => {})).resolves.toBe("npmjs")
      expect(beforeRetry).toEqual(expected)
    } finally {
      metadata.mockRestore()
      stderr.mockRestore()
      runCommand.mockReset()
      vi.unstubAllEnvs()
      fs.rmSync(homeDir, { recursive: true, force: true })
    }
  })

  it("keeps a missing release followed by a timeout distinct from all sources missing it", async () => {
    const m = machine()
    const latest = "0.1.0-alpha.896"
    m.deps.lookupLatest = async () => lookup(latest, { answers: [{ source: "npmjs", version: latest }] })
    simulateInstalls(m.deps)
    const missing = (_file: string, _args: string[], _options: { timeout: number }, done: CommandDone) =>
      done(Object.assign(new Error("not served"), { code: 1 }), "", "npm error code ETARGET")
    runCommand.mockImplementationOnce(missing)
    expect((await runSelfUpdate(m.deps)).outcome).toBe("install-failed")
    runCommand.mockImplementation(missing)
    expect((await runSelfUpdate(m.deps)).outcome).toBe("deferred")
  })

  it.each([0, 1, 2])("keeps a completed error at source %i visible among install timeouts", async failed => {
    const m = machine()
    simulateInstalls(m.deps, failed)
    const result = await runSelfUpdate(m.deps)
    expect(result.outcome).toBe("install-failed")
    expect(result.summary).toContain("npm error code ETIMEDOUT")
    expect(m.state).toMatchObject({ currentVersion: "0.1.0-alpha.805", failedVersions: [], consecutiveFailures: 1 })
    expect(m.deps.activate).not.toHaveBeenCalled()
  })

  it.each([
    [new DOMException("The operation timed out", "TimeoutError"), "install-timed-out"],
    [new DOMException("Interrupted", "AbortError"), "install-failed"],
    [new Error("download timed out"), "install-failed"],
  ] as const)("counts only an actual download deadline at the GitHub source (%#)", async (error, outcome) => {
    const latest = "0.1.0-alpha.896"
    const m = machine({ latest, current: null })
    m.deps.lookupLatest = async () => lookup(latest, {
      answers: [{ source: "github", version: latest, tarballUrl: "https://example.test/cli.tgz", sha256: "a".repeat(64) }],
    })
    simulateInstalls(m.deps, undefined, async () => { throw error })
    expect((await runSelfUpdate(m.deps)).outcome).toBe(outcome)
    expect(m.state).toMatchObject({ currentVersion: null, failedVersions: [] })
  })

  it("keeps a failed digest check visible when every subsequent attempt times out", async () => {
    const latest = "0.1.0-alpha.896"
    const m = machine({ latest })
    m.deps.lookupLatest = async () => lookup(latest, {
      answers: [{ source: "github", version: latest, tarballUrl: "https://example.test/cli.tgz", sha256: "a".repeat(64) }],
    })
    const download = vi.fn()
      .mockImplementationOnce(async (_url, file) => fs.writeFileSync(file, "wrong bytes"))
      .mockRejectedValue(new DOMException("The operation timed out", "TimeoutError"))
    simulateInstalls(m.deps, undefined, download)
    const result = await runSelfUpdate(m.deps)
    expect(result.outcome).toBe("install-failed")
    expect(result.summary).toContain("does not match the release digest")
    expect(m.state).toMatchObject({ currentVersion: "0.1.0-alpha.805", failedVersions: [] })
  })

  it.each([true, false])("recognizes a stopped download after headers only when its deadline elapsed (%s)", async elapsed => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-download-"))
    const timer = new AbortController()
    const signal = vi.spyOn(AbortSignal, "timeout").mockReturnValue(timer.signal)
    const interrupted = new DOMException("Body stopped", "AbortError")
    const deadline = new DOMException("Deadline elapsed", "TimeoutError")
    vi.stubGlobal("fetch", async () => new Response(new ReadableStream({
      pull(controller) {
        if (elapsed) timer.abort(deadline)
        controller.error(interrupted)
      },
    })))
    try {
      await expect(releaseSourceDeps.download!("https://example.test/cli.tgz", path.join(dir, "cli.tgz"), 600_000))
        .rejects.toBe(elapsed ? deadline : interrupted)
    } finally {
      signal.mockRestore()
      vi.unstubAllGlobals()
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  it.each([
    "npm error code ETARGET",
    "npm error code E404\nnpm error 404 GET https://registry.npmjs.org/@ouro.bot/cli/-/cli-0.1.0-alpha.896.tgz",
  ])("defers, without a failure count or a bad-release mark, when npm lists the version but does not serve its tarball (%#)", async (said) => {
    const m = machine()
    vi.mocked(m.deps.install).mockRejectedValueOnce(new Error(said))

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("deferred")
    expect(result.summary).toContain("tarball is not served yet")
    expect(m.state).toMatchObject({ failedVersions: [], consecutiveFailures: 0, detail: said })
  })

  const tarball404 = [
    "npm error code E404",
    "npm error 404 Not Found - GET https://registry.npmjs.org/@ouro.bot/cli/-/cli-0.1.0-alpha.896.tgz - Not found",
    "npm error 404",
    "npm error 404 Note that you can also install from a",
    "npm error 404 tarball, folder, http url, or git url.",
    "npm error A complete log of this run can be found in: /tmp/npm-debug.log",
  ].join("\n")
  const notarget = [
    "npm error code ETARGET",
    "npm error notarget No matching version found for @ouro.bot/cli@0.1.0-alpha.896.",
    "npm error notarget In most cases you or one of your dependencies are requesting",
    "npm error notarget a package version that doesn't exist.",
    "npm error A complete log of this run can be found in: /tmp/npm-debug.log",
  ].join("\n")
  const denied = [
    "npm error code EACCES",
    "npm error syscall mkdir",
    "npm error path /test/node_modules",
    `npm error ${"stack trace ".repeat(100)}`,
    "npm error The operation was rejected by your operating system.",
    "npm error A complete log of this run can be found in: /tmp/npm-debug.log",
  ].join("\n")
  const metadata404 = [
    "npm warn tarball tarball data for other@https://mirror.test/other/-/other-1.0.0.tgz seems to be corrupted. Trying again.",
    "npm error code E404",
    "npm error 404 Not Found - GET https://registry.npmjs.org/@ouro.bot%2fcli - Not found",
    "npm error 404 '@ouro.bot/cli@0.1.0-alpha.896' is not in this registry.",
    "npm error 404 Note that you can also install from a",
    "npm error 404 tarball, folder, http url, or git url.",
    "npm error A complete log of this run can be found in: /tmp/npm-debug.log",
  ].join("\n")

  it.each([
    [tarball404, tarball404, "deferred", "E404", "E404"],
    [notarget, notarget, "deferred", "ETARGET", "ETARGET"],
    [notarget, tarball404, "deferred", "ETARGET", "E404"],
    [notarget, "npm error code \x1b[31mETARGET\x1b[0m", "deferred", "ETARGET", "ETARGET"],
    [notarget, denied, "install-failed", "ETARGET", "EACCES"],
    [notarget, "npm error code E404\nnpm error 404 Not Found - GET https://example.test/other", "install-failed", "ETARGET", "E404"],
    [notarget, metadata404, "install-failed", "ETARGET", "E404"],
    [notarget, tarball404.replace("@ouro.bot", "@other"), "install-failed", "ETARGET", "E404"],
    [notarget, tarball404.replace("alpha.896", "alpha.895"), "install-failed", "ETARGET", "E404"],
    [notarget, tarball404.replace("@ouro.bot/cli", "registry/%40ouro.bot%2Fcli").replace(".tgz", ".tgz?download=1"), "deferred", "ETARGET", "E404"],
  ])("classifies multiline npm failures before shortening the diagnostics (%#)", async (mirror, direct, outcome, mirrorCode, directCode) => {
    const m = machine()
    const cliHome = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-install-"))
    m.deps.lookupLatest = async () => lookup("0.1.0-alpha.896", { answers: [{ source: "npmjs", version: "0.1.0-alpha.896" }] })
    m.deps.install = (version, found, beforeNpm) => installRelease(version, found, cliHome, {
      beforeNpm,
      execFile: async (command, args, { timeoutMs }) => {
        const stderr = args.includes("--registry") ? direct : mirror
        throw new Error(commandFailure(command, args, { message: "Command failed" }, stderr, timeoutMs))
      },
    })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe(outcome)
    expect(m.state).toMatchObject({ outcome, consecutiveFailures: outcome === "deferred" ? 0 : 1, failedVersions: [], currentVersion: "0.1.0-alpha.805" })
    expect(m.state?.detail).toContain(`npm-registry: npm install failed: npm error code ${mirrorCode}`)
    const prefix = direct === metadata404 ? "" : "npm install failed: "
    expect(m.state?.detail).toContain(`npmjs: ${prefix}npm error code ${directCode}`)
    expect(m.state?.detail).toMatch(/; npmjs: .{1,400}\)$/)
    expect(formatUpdateStatusLine(m.state, { now: NOW, macUpdates: { by: "updater" } }).includes("needs attention")).toBe(outcome === "install-failed")
    expect(m.deps.activate).not.toHaveBeenCalled()
  })

  it("does not infer a publishing delay when no install source was tried", async () => {
    const m = machine()
    m.deps.install = (version, _found, beforeNpm) => installRelease(version, { latestVersion: version, answers: [] }, fs.mkdtempSync(path.join(os.tmpdir(), "ouro-install-")), {
      githubOnly: true, beforeNpm, execFile: vi.fn(),
    })
    expect((await runSelfUpdate(m.deps)).outcome).toBe("install-failed")
  })

  it.each([
    ["https://example.test/0.1.0-alpha.896.tgz", "deferred"],
    ["https://example.test/other.tgz", "install-failed"],
  ])("checks the failed GET against the selected GitHub asset (%#)", async (url, outcome) => {
    const m = machine()
    const cliHome = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-install-"))
    m.deps.install = (version, found, beforeNpm) => installRelease(version, found, cliHome, {
      beforeNpm,
      execFile: async (command, args, { timeoutMs }) => {
        const stderr = args.includes(`@ouro.bot/cli@${version}`) ? notarget : `npm error code E404\nnpm error 404 GET ${url}`
        throw new Error(commandFailure(command, args, { message: "Command failed" }, stderr, timeoutMs))
      },
    })
    expect((await runSelfUpdate(m.deps)).outcome).toBe(outcome)
  })

  it("flags, not defers, a run where every source failed and only the mirror said ETARGET", async () => {
    const m = machine()
    vi.mocked(m.deps.install).mockImplementationOnce(() => installRelease("0.1.0-alpha.896", lookup("0.1.0-alpha.896"), fs.mkdtempSync(path.join(os.tmpdir(), "ouro-install-")), {
      execFile: vi.fn(async (_command: string, args: string[]) => {
        throw new Error(args.at(-1) === "@ouro.bot/cli@0.1.0-alpha.896" ? "npm error code ETARGET" : "npm error code ENOTCONN")
      }),
    }))

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("install-failed")
    expect(m.state).toMatchObject({ outcome: "install-failed", consecutiveFailures: 1 })
    expect(m.state?.detail).toBe("could not install 0.1.0-alpha.896 from any source (npm-registry: npm error code ETARGET; github: npm error code ENOTCONN; npmjs: npm error code ENOTCONN)")
    expect(formatUpdateStatusLine(m.state, { now: NOW, macUpdates: { by: "updater" } })).toContain("needs attention: install-failed")

    const allNotServed = machine()
    vi.mocked(allNotServed.deps.install).mockRejectedValueOnce(Object.assign(new Error("not yet"), { failures: ["npm-registry: npm error code ETARGET", "npmjs: npm error code ETARGET"] }))
    expect((await runSelfUpdate(allNotServed.deps)).outcome).toBe("deferred")
  })

  it("still fails an install on a 404 that is not a tarball, or on another error", async () => {
    const m = machine()
    vi.mocked(m.deps.install).mockRejectedValueOnce(new Error("npm error code E404\nnpm error 404 not found: @ouro.bot/other"))
    expect((await runSelfUpdate(m.deps)).outcome).toBe("install-failed")
  })

  it("stops before installing when the disk is too full for another version, without marking the release bad", async () => {
    const m = machine()
    m.deps.diskSpace = () => ({ freeBytes: 150 * 1024 * 1024, neededBytes: 287 * 1024 * 1024 })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("install-failed")
    expect(result.summary).toBe("not enough free disk to install 0.1.0-alpha.896: 150 MiB free, about 287 MiB needed; staying on 0.1.0-alpha.805")
    expect(m.deps.install).not.toHaveBeenCalled()
    expect(m.current).toBe("0.1.0-alpha.805")
    expect(m.state).toMatchObject({ failedVersions: [], consecutiveFailures: 1 })
  })

  it("installs when there is room, or when free disk cannot be measured", async () => {
    const roomy = machine()
    roomy.deps.diskSpace = () => ({ freeBytes: 600 * 1024 * 1024, neededBytes: 287 * 1024 * 1024 })
    expect((await runSelfUpdate(roomy.deps)).outcome).toBe("updated")
    const unknown = machine()
    unknown.deps.diskSpace = () => null
    expect((await runSelfUpdate(unknown.deps)).outcome).toBe("updated")
  })

  it("rechecks disk after each round of pruning and stops when the install fits", async () => {
    const tight = machine()
    let free = 150
    tight.deps.diskSpace = () => ({ freeBytes: free * 1024 * 1024, neededBytes: 287 * 1024 * 1024 })
    tight.deps.reclaimDisk = vi.fn(() => { free = 400 })
    expect((await runSelfUpdate(tight.deps)).outcome).toBe("updated")
    expect(tight.deps.reclaimDisk).toHaveBeenCalledTimes(1)

    const stillTight = machine()
    stillTight.deps.diskSpace = () => ({ freeBytes: 150 * 1024 * 1024, neededBytes: 287 * 1024 * 1024 })
    stillTight.deps.reclaimDisk = vi.fn()
    stillTight.deps.previousFrees = () => 200 * 1024 * 1024
    const result = await runSelfUpdate(stillTight.deps)
    expect(result.outcome).toBe("install-failed")
    expect(stillTight.deps.reclaimDisk).toHaveBeenCalledTimes(2)
    expect(stillTight.deps.install).not.toHaveBeenCalled()

    const noCurrent = machine({ current: null })
    noCurrent.deps.diskSpace = stillTight.deps.diskSpace
    noCurrent.deps.reclaimDisk = vi.fn()
    expect((await runSelfUpdate(noCurrent.deps)).outcome).toBe("install-failed")
    expect(noCurrent.deps.reclaimDisk).toHaveBeenCalledOnce()

    const unmeasurable = machine()
    let measured = false
    unmeasurable.deps.diskSpace = () => measured ? null : { freeBytes: 150 * 1024 * 1024, neededBytes: 287 * 1024 * 1024 }
    unmeasurable.deps.reclaimDisk = vi.fn(() => { measured = true })
    expect((await runSelfUpdate(unmeasurable.deps)).outcome).toBe("updated")
    expect(unmeasurable.deps.reclaimDisk).toHaveBeenCalledOnce()

    const roomy = machine()
    roomy.deps.diskSpace = () => ({ freeBytes: 600 * 1024 * 1024, neededBytes: 287 * 1024 * 1024 })
    roomy.deps.reclaimDisk = vi.fn()
    await runSelfUpdate(roomy.deps)
    expect(roomy.deps.reclaimDisk).not.toHaveBeenCalled()
  })

  it.each(["daemon", "intent", "missing current", "unknown daemon", "silent daemon"])("protects the previous release under disk pressure: %s", async reason => {
    const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-protected-"))
    try {
      const cli = path.join(homeDir, ".ouro-cli")
      const previous = "0.1.0-alpha.804"
      const current = "0.1.0-alpha.805"
      const versions = path.join(cli, "versions")
      fs.mkdirSync(path.join(versions, previous), { recursive: true })
      if (reason !== "missing current") fs.mkdirSync(path.join(versions, current))
      fs.symlinkSync(path.join(versions, current), path.join(cli, "CurrentVersion"))
      fs.symlinkSync(path.join(versions, previous), path.join(cli, "previous"))
      const socketPath = path.join(homeDir, "test.sock")
      if (reason === "silent daemon") fs.writeFileSync(socketPath, "")
      const local = createDefaultSelfUpdateDeps({ homeDir, socketPath })
      const m = machine({
        current, daemonVersion: reason === "daemon" ? previous : reason === "unknown daemon" ? "unknown" : null,
        intent: reason === "intent" ? { schemaVersion: 1, mode: "latest", targetVersion: previous } : null,
      })
      m.deps.diskSpace = withNpm => ({ freeBytes: 170, neededBytes: withNpm ? 220 : 160 })
      m.deps.install = async (_version, _found, beforeNpm) => { beforeNpm(); return "npmjs" }
      const deps = { ...local, ...m.deps }
      expect((await runSelfUpdate(deps)).outcome).toBe("install-failed")
      expect(fs.existsSync(path.join(versions, previous))).toBe(true)
      if (reason === "silent daemon" || reason === "unknown daemon") {
        fs.mkdirSync(path.join(versions, "0.1.0-alpha.896"))
        fs.writeFileSync(path.join(cli, "self-update.json"), JSON.stringify({ schemaVersion: 1, enabled: true, lean: true, keepVersions: 2, reserveMb: 64, minMemAvailableMb: 250 }))
        deps.isInstalled = () => true
        deps.directRestart = true
        deps.memory = () => ({ availableBytes: 0, floorBytes: 1 })
        deps.sleep = async () => {}
        expect((await runSelfUpdate(deps)).outcome).toBe("deferred")
        expect(fs.existsSync(path.join(versions, previous))).toBe(true)
      }
    } finally {
      fs.rmSync(homeDir, { recursive: true, force: true })
    }
  })

  /** A machine with files on disk: a previous version of 1 MiB of its own and 1 MiB shared with the current one. */
  function onDisk() {
    const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-way-back-"))
    const cli = path.join(homeDir, ".ouro-cli")
    const dir = (version: string) => path.join(cli, "versions", version)
    const [previous, current] = ["0.1.0-alpha.804", "0.1.0-alpha.805"]
    for (const version of [previous, current]) fs.mkdirSync(dir(version), { recursive: true })
    fs.writeFileSync(path.join(dir(previous), "own"), Buffer.alloc(1024 ** 2, 1))
    fs.writeFileSync(path.join(dir(current), "shared"), Buffer.alloc(1024 ** 2, 1))
    fs.linkSync(path.join(dir(current), "shared"), path.join(dir(previous), "shared"))
    fs.symlinkSync(dir(current), path.join(cli, "CurrentVersion"))
    fs.symlinkSync(dir(previous), path.join(cli, "previous"))
    const local = createDefaultSelfUpdateDeps({ homeDir, socketPath: path.join(homeDir, "none.sock") })
    const m = machine()
    const hasLink = () => fs.readdirSync(cli).includes("previous")
    return { homeDir, dir, previous, current, hasLink, m, deps: () => ({ ...local, ...m.deps }) }
  }

  it("keeps the previous version when removing it would still leave too little room", async () => {
    const d = onDisk()
    try {
      fs.mkdirSync(d.dir("0.1.0-alpha.803"))
      // The previous version takes 2 MiB, but removing it frees only the 1 MiB it doesn't share.
      d.m.deps.diskSpace = () => ({ freeBytes: 0, neededBytes: 1.5 * 1024 ** 2 })
      expect((await runSelfUpdate(d.deps())).outcome).toBe("install-failed")
      expect(fs.existsSync(d.dir("0.1.0-alpha.803"))).toBe(false)
      expect(fs.existsSync(d.dir(d.previous))).toBe(true)
      expect(d.hasLink()).toBe(true)
      expect(d.m.state).not.toHaveProperty("removedPrevious")
    } finally {
      fs.rmSync(d.homeDir, { recursive: true, force: true })
    }
  })

  it("keeps the previous version when memory is too short to install", async () => {
    const d = onDisk()
    try {
      d.m.deps.diskSpace = () => ({ freeBytes: 0, neededBytes: 1024 ** 2 })
      d.m.deps.memory = () => ({ availableBytes: 180 * 1024 ** 2, floorBytes: 250 * 1024 ** 2 })
      expect((await runSelfUpdate(d.deps())).summary).toContain("not enough free memory")
      expect(fs.existsSync(d.dir(d.previous))).toBe(true)
    } finally {
      fs.rmSync(d.homeDir, { recursive: true, force: true })
    }
  })

  it("keeps the recorded way back when the version it removes next is one that failed", async () => {
    const d = onDisk()
    try {
      d.m.deps.readState = () => ({
        schemaVersion: 1, lastRunAt: "", outcome: "rolled-back", currentVersion: d.current, consecutiveFailures: 1, detail: "",
        failedVersions: [d.previous], removedPrevious: "0.1.0-alpha.803",
      })
      d.m.deps.diskSpace = () => ({ freeBytes: fs.existsSync(d.dir(d.previous)) ? 0 : 1024 ** 2, neededBytes: 1024 ** 2 })
      d.m.deps.install = async () => { throw new Error("npm failed") }
      expect((await runSelfUpdate(d.deps())).outcome).toBe("install-failed")
      expect(fs.existsSync(d.dir(d.previous))).toBe(false)
      expect(d.m.state?.removedPrevious).toBe("0.1.0-alpha.803")
    } finally {
      fs.rmSync(d.homeDir, { recursive: true, force: true })
    }
  })

  it("counts what npm has on disk at its fullest, and only the download to look at a release", async () => {
    const d = onDisk()
    try {
      const own = path.join(d.dir(d.current), "node_modules", "@ouro.bot", "cli")
      fs.mkdirSync(own, { recursive: true })
      fs.writeFileSync(path.join(own, "own"), Buffer.alloc(40 * 1024 ** 2, 1))
      const { diskSpace } = createDefaultSelfUpdateDeps({ homeDir: d.homeDir, socketPath: path.join(d.homeDir, "none.sock") })
      expect(diskSpace!(true)!.neededBytes).toBeLessThan(108 * 1024 ** 2)
      fs.writeFileSync(path.join(d.homeDir, ".ouro-cli", "self-update.json"), JSON.stringify({ schemaVersion: 1, enabled: true, lean: true, keepVersions: 2, reserveMb: 0, minMemAvailableMb: 250 }))
      // With npm on a lean machine, a 92 MB version took 305 to 319 MB, and 280 MB was too little (#4427).
      expect(diskSpace!(true)!.neededBytes).toBeGreaterThan(41 * (305 / 92) * 1024 ** 2)
      expect(diskSpace!(false)!.neededBytes).toBeLessThan(106 * 1024 ** 2)
      expect(diskSpace!(false)!.downloadBytes).toBeLessThan(21 * 1024 ** 2)
    } finally {
      fs.rmSync(d.homeDir, { recursive: true, force: true })
    }
  })

  it("leaves no link to a previous version it removed when the install then fails, and records its name until an update succeeds", async () => {
    const d = onDisk()
    try {
      d.m.deps.diskSpace = () => ({ freeBytes: fs.existsSync(d.dir(d.previous)) ? 0 : 1024 ** 2, neededBytes: 1024 ** 2 })
      d.m.deps.install = vi.fn(async () => { throw new Error("npm failed") })
      expect((await runSelfUpdate(d.deps())).outcome).toBe("install-failed")
      expect(d.m.deps.install).toHaveBeenCalledOnce()
      expect(fs.existsSync(d.dir(d.previous))).toBe(false)
      expect(d.hasLink()).toBe(false)
      expect(d.m.state?.removedPrevious).toBe(d.previous)

      expect((await runSelfUpdate(d.deps())).outcome).toBe("install-failed")
      expect(d.m.state?.removedPrevious).toBe(d.previous)
      // Naming the version already in use updates nothing, so the way back stays.
      expect((await runSelfUpdate({ ...d.deps(), isInstalled: () => true }, d.current)).outcome).toBe("updated")
      expect(d.m.state?.removedPrevious).toBe(d.previous)

      d.m.deps.install = vi.fn(async () => "github" as const)
      expect((await runSelfUpdate(d.deps())).outcome).toBe("updated")
      expect(d.m.state).not.toHaveProperty("removedPrevious")
    } finally {
      fs.rmSync(d.homeDir, { recursive: true, force: true })
    }
  })

  it("stops before installing while MemAvailable is below the floor, and installs at or above it", async () => {
    const low = machine()
    low.deps.memory = () => ({ availableBytes: 180 * 1024 * 1024, floorBytes: 250 * 1024 * 1024 })
    const result = await runSelfUpdate(low.deps)
    expect(result.outcome).toBe("install-failed")
    expect(result.summary).toBe("not enough free memory to install 0.1.0-alpha.896: MemAvailable 180 MB, below the 250 MB floor; staying on 0.1.0-alpha.805")
    expect(low.deps.install).not.toHaveBeenCalled()
    expect(low.state).toMatchObject({ failedVersions: [] })
    const enough = machine()
    enough.deps.memory = () => ({ availableBytes: 250 * 1024 * 1024, floorBytes: 250 * 1024 * 1024 })
    expect((await runSelfUpdate(enough.deps)).outcome).toBe("updated")
    const unknown = machine()
    unknown.deps.memory = () => null
    expect((await runSelfUpdate(unknown.deps)).outcome).toBe("updated")
  })

  it("checks room for a release's own files first, and for its dependencies too only when npm has to run", async () => {
    const MB = 1024 * 1024
    const m = machine()
    m.deps.diskSpace = vi.fn((withNpm: boolean) => ({ freeBytes: 150 * MB, neededBytes: (withNpm ? 219 : 148) * MB }))
    expect((await runSelfUpdate(m.deps)).outcome).toBe("updated")
    expect(m.deps.diskSpace).toHaveBeenCalledTimes(1)

    const npm = machine()
    npm.deps.diskSpace = m.deps.diskSpace
    npm.deps.install = vi.fn(async (_version, _lookup, beforeNpm) => { beforeNpm(); return "npmjs" as const })
    const result = await runSelfUpdate(npm.deps)
    expect(result).toMatchObject({ outcome: "install-failed", summary: "not enough free disk to install 0.1.0-alpha.896: 150 MiB free, about 219 MiB needed; staying on 0.1.0-alpha.805" })
    expect(npm.state).toMatchObject({ failedVersions: [] })
    npm.deps.diskSpace = () => null
    expect((await runSelfUpdate(npm.deps)).outcome).toBe("updated")
  })

  it("while a version waits for its switch, removes the versions beyond the ones to keep", async () => {
    const MB = 1024 * 1024
    const m = machine({ daemonRunning: true })
    m.deps.memory = () => ({ availableBytes: 300 * MB, floorBytes: 250 * MB })
    m.deps.sleep = async () => undefined
    m.deps.pruneWaiting = vi.fn()
    expect((await runSelfUpdate(m.deps)).outcome).toBe("deferred")
    expect(m.deps.pruneWaiting).toHaveBeenCalledWith("0.1.0-alpha.896", [])
  })

  it("restarts a running daemon only once MemAvailable clears the floor plus the restart's headroom", async () => {
    const MB = 1024 * 1024
    const floor = 250 * MB
    // Before installing, 300 MB clears the floor; before restarting, the pass waits for floor + 128 MB.
    const readings = [300, 300, 340, 380].map((mb) => ({ availableBytes: mb * MB, floorBytes: floor }))
    const waits = machine({ daemonRunning: true })
    waits.deps.memory = () => readings.shift() ?? { availableBytes: 380 * MB, floorBytes: floor }
    waits.deps.sleep = vi.fn(async () => undefined)
    expect((await runSelfUpdate(waits.deps)).outcome).toBe("updated")
    expect(waits.deps.sleep).toHaveBeenCalledTimes(2)
    expect(waits.deps.sleep).toHaveBeenCalledWith(10_000)
    expect(waits.deps.restartDaemon).toHaveBeenCalledWith("0.1.0-alpha.896")

    const stays = machine({ daemonRunning: true })
    stays.deps.memory = () => ({ availableBytes: 300 * MB, floorBytes: floor })
    stays.deps.sleep = vi.fn(async () => undefined)
    const deferred = await runSelfUpdate(stays.deps)
    expect(deferred.outcome).toBe("deferred")
    expect(deferred.summary).toBe("0.1.0-alpha.896 is installed but waits for memory: 300 MB available; need 250 MB free plus 128 MB for the switch. Trying again next pass")
    expect(stays.deps.sleep).toHaveBeenCalledTimes(18)
    expect(stays.deps.activate).not.toHaveBeenCalled()
    expect(stays.deps.restartDaemon).not.toHaveBeenCalled()
    expect(stays.current).toBe("0.1.0-alpha.805")
    expect(stays.state).toMatchObject({ outcome: "deferred", failedVersions: [], consecutiveFailures: 0, latestVersion: "0.1.0-alpha.896" })

    // The next pass finds it installed: no second download, and the switch as soon as there is memory.
    const next = machine({ daemonRunning: true })
    next.deps.isInstalled = (version) => version === "0.1.0-alpha.896"
    next.deps.diskSpace = () => ({ freeBytes: 0, neededBytes: 287 * MB })
    next.deps.memory = () => ({ availableBytes: 400 * MB, floorBytes: floor })
    expect((await runSelfUpdate(next.deps)).outcome).toBe("updated")
    expect(next.deps.install).not.toHaveBeenCalled()
    expect(next.deps.smokeTest).toHaveBeenCalledWith("0.1.0-alpha.896")
    expect(next.state).toMatchObject({ outcome: "updated", source: "github" })

    // A stopped daemon needs no restart, so low memory doesn't hold back the switch.
    const stopped = machine({ daemonRunning: false })
    stopped.deps.memory = () => ({ availableBytes: 300 * MB, floorBytes: floor })
    expect((await runSelfUpdate(stopped.deps)).outcome).toBe("updated")
  })

  it("waits on a real timer when no sleep is given", async () => {
    vi.useFakeTimers()
    try {
      const MB = 1024 * 1024
      const readings = [300, 300, 400]
      const m = machine({ daemonRunning: true })
      m.deps.memory = () => ({ availableBytes: (readings.shift() ?? 400) * MB, floorBytes: 250 * MB })
      const pass = runSelfUpdate(m.deps)
      await vi.advanceTimersByTimeAsync(10_000)
      expect((await pass).outcome).toBe("updated")
    } finally {
      vi.useRealTimers()
    }
  })

  it("stringifies a non-Error install failure", async () => {
    const m = machine()
    vi.mocked(m.deps.install).mockRejectedValueOnce("npm exploded")
    expect((await runSelfUpdate(m.deps)).summary).toBe("npm exploded")
  })

  it("reports unreachable sources", async () => {
    const m = machine({ latest: null })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("unreachable")
    expect(result.summary).toBe("no release source answered (npmjs: socket closed; github: HTTP 503)")
  })

  it("reports current when nothing newer is published", async () => {
    const m = machine({ latest: "0.1.0-alpha.805" })
    const result = await runSelfUpdate(m.deps)
    expect(result.outcome).toBe("current")
    expect(m.state).toMatchObject({ outcome: "current", source: "github" })
    expect(m.deps.install).not.toHaveBeenCalled()
  })

  it("honors a fresh rollback pin and says when updates resume", async () => {
    const pinnedAt = new Date(NOW - 60_000).toISOString()
    const m = machine({ intent: { schemaVersion: 1, mode: "pinned", targetVersion: "0.1.0-alpha.805", pinnedAt, reason: "rollback" } })

    const result = await runSelfUpdate(m.deps)

    const until = new Date(NOW - 60_000 + PIN_MAX_AGE_MS).toISOString()
    expect(result.outcome).toBe("pinned")
    expect(result.summary).toContain(`unattended updates resume after ${until}`)
    expect(m.state).toMatchObject({ outcome: "pinned", detail: `pin honored until ${until}` })
    expect(m.deps.lookupLatest).not.toHaveBeenCalled()
  })

  it("expires a stale rollback pin and updates", async () => {
    const pinnedAt = new Date(NOW - PIN_MAX_AGE_MS - 1).toISOString()
    const m = machine({ intent: { schemaVersion: 1, mode: "pinned", targetVersion: "0.1.0-alpha.805", pinnedAt } })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("updated")
    expect(m.intent?.mode).toBe("latest")
  })

  it("writes a start time into a legacy pin with no timestamp, then expires it to latest", async () => {
    const legacy: VersionIntent = { schemaVersion: 1, mode: "pinned", targetVersion: "0.1.0-alpha.805" }
    const m = machine({ intent: legacy })

    expect((await runSelfUpdate(m.deps)).outcome).toBe("pinned")
    expect(m.intent).toEqual({ ...legacy, pinnedAt: new Date(NOW).toISOString() })

    const later = machine({ intent: { ...legacy, pinnedAt: new Date(NOW - PIN_MAX_AGE_MS - 1).toISOString() }, latest: "0.1.0-alpha.805" })
    expect((await runSelfUpdate(later.deps)).outcome).toBe("current")
    expect(later.intent).toEqual({ schemaVersion: 1, mode: "latest", targetVersion: "0.1.0-alpha.805" })

    const garbled = machine({ intent: { ...legacy, pinnedAt: "not a date" } })
    expect((await runSelfUpdate(garbled.deps)).outcome).toBe("pinned")
    expect(garbled.intent?.pinnedAt).toBe(new Date(NOW).toISOString())
  })

  it("names unreachable sources when reporting current", async () => {
    const m = machine({ latest: "0.1.0-alpha.805" })
    const result = await runSelfUpdate(m.deps)
    expect(result.summary).toBe("current at 0.1.0-alpha.805 (unreachable: npmjs: socket closed)")

    const clean = machine()
    vi.mocked(clean.deps.lookupLatest).mockResolvedValueOnce({ latestVersion: "0.1.0-alpha.805", answers: [{ source: "npmjs", version: "0.1.0-alpha.805" }] })
    expect((await runSelfUpdate(clean.deps)).summary).toBe("current at 0.1.0-alpha.805")
  })

  it("never reports current when only a lagging npm mirror answered", async () => {
    const m = machine({ current: "0.1.0-alpha.1836" })
    vi.mocked(m.deps.lookupLatest).mockResolvedValueOnce({
      latestVersion: "0.1.0-alpha.1836",
      answers: [
        { source: "npmjs", error: "fetch failed" },
        { source: "github", error: "HTTP 403 from api.github.com" },
        { source: "npm-registry", version: "0.1.0-alpha.1836" },
      ],
    })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("unreachable")
    expect(m.state?.outcome).toBe("unreachable")
    expect(m.state?.consecutiveFailures).toBe(1)
    expect(m.state?.detail).toBe(
      "cannot confirm 0.1.0-alpha.1836 is the newest release: only the configured npm registry answered (0.1.0-alpha.1836), and it can lag behind"
        + " (unreachable: npmjs: fetch failed; github: HTTP 403 from api.github.com)",
    )
    expect(m.deps.install).not.toHaveBeenCalled()
  })

  it("updates from GitHub alone when npm is blocked, the mirror is stale and only the gh token gets past the rate limit", async () => {
    const target = "0.1.0-alpha.2226"
    const name = `ouro.bot-cli-${target}.tgz`
    const tarballUrl = `${GITHUB_DOWNLOAD_BASE}v${target}/${name}`
    const bytes = Buffer.from("packed cli")
    const bot = { login: "github-actions[bot]" }
    const sources = (githubToken: () => string | null): ReleaseSourceDeps => ({
      fetchJson: vi.fn(async (url: string, _timeoutMs: number, headers?: Record<string, string>) => {
        if (url !== GITHUB_RELEASES_API) throw new Error("fetch failed")
        if (headers?.authorization !== "Bearer gho_test") throw new Error("HTTP 403 from api.github.com")
        return [{ tag_name: `v${target}`, author: bot, assets: [{ name, browser_download_url: tarballUrl, uploader: bot, digest: `sha256:${createHash("sha256").update(bytes).digest("hex")}` }] }]
      }),
      execFile: vi.fn(async (_command: string, args: string[]) => {
        if (args[0] === "view") return "\"0.1.0-alpha.1836\""
        if (args.at(-1) === `@ouro.bot/cli@${target}`) throw new Error("npm error code ETARGET | No matching version found")
        if (args.includes("--registry")) throw new Error("npm error code ENOTCONN")
        return ""
      }),
      download: vi.fn(async (_url: string, file: string) => fs.writeFileSync(file, bytes)),
      githubToken,
      hasCustomNpmRegistry: () => true,
    })
    const wire = (m: ReturnType<typeof machine>, d: ReleaseSourceDeps) => {
      m.deps.lookupLatest = () => lookupLatestRelease(d)
      m.deps.install = (version, found) => installRelease(version, found, fs.mkdtempSync(path.join(os.tmpdir(), "ouro-install-")), d)
    }

    const withGh = machine({ current: "0.1.0-alpha.1836" })
    const d = sources(() => "gho_test")
    wire(withGh, d)
    const updated = await runSelfUpdate(withGh.deps)
    expect(updated.outcome).toBe("updated")
    expect(withGh.state).toMatchObject({ outcome: "updated", currentVersion: target, source: "github" })
    expect(d.download).toHaveBeenCalledWith(tarballUrl, expect.any(String), 600_000)

    const withoutGh = machine({ current: "0.1.0-alpha.1836" })
    wire(withoutGh, sources(() => null))
    const stuck = await runSelfUpdate(withoutGh.deps)
    expect(stuck.outcome).toBe("unreachable")
    expect(withoutGh.state?.outcome).not.toBe("current")
    expect(withoutGh.state?.detail).toContain("npmjs: fetch failed; github: HTTP 403 from api.github.com")
  })

  it("records a failure with every source's reason when no source answers", async () => {
    const m = machine({ latest: null })
    const result = await runSelfUpdate(m.deps)
    expect(result.outcome).toBe("unreachable")
    expect(m.state?.outcome).toBe("unreachable")
    expect(m.state?.detail).toBe("no release source answered (npmjs: socket closed; github: HTTP 503)")
  })

  it("restarts a daemon still running an older version after an interrupted pass", async () => {
    const m = machine({ latest: "0.1.0-alpha.805", daemonVersion: "0.1.0-alpha.804" })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("updated")
    expect(result.summary).toBe("daemon was still running 0.1.0-alpha.804; restarted it on 0.1.0-alpha.805 and it is healthy")
    expect(m.deps.restartDaemon).toHaveBeenCalledWith("0.1.0-alpha.805")
  })

  it("rolls back to the running daemon's version when the interrupted restart is unhealthy", async () => {
    const m = machine({ latest: "0.1.0-alpha.805", daemonVersion: "0.1.0-alpha.804" })
    vi.mocked(m.deps.restartDaemon).mockResolvedValueOnce({ ok: false, detail: "no answer" })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("rolled-back")
    expect(m.current).toBe("0.1.0-alpha.804")
    expect(m.intent).toMatchObject({ mode: "pinned", targetVersion: "0.1.0-alpha.804", reason: "auto-rollback" })
    expect(m.state?.failedVersions).toEqual(["0.1.0-alpha.805"])
  })

  it("leaves a daemon running a newer release than CurrentVersion alone", async () => {
    const m = machine({ current: "0.1.0-alpha.1704", latest: "0.1.0-alpha.1704", daemonVersion: "0.1.0-alpha.1711" })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("current")
    expect(m.deps.restartDaemon).not.toHaveBeenCalled()
    expect(m.current).toBe("0.1.0-alpha.1704")
  })

  it("moves a daemon off a newer release that already failed on this machine", async () => {
    const m = machine({
      current: "0.1.0-alpha.805",
      latest: "0.1.0-alpha.805",
      daemonVersion: "0.1.0-alpha.896",
      state: { schemaVersion: 1, lastRunAt: new Date(NOW).toISOString(), outcome: "rolled-back", currentVersion: "0.1.0-alpha.805", failedVersions: ["0.1.0-alpha.896"], consecutiveFailures: 1 },
    })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("updated")
    expect(m.deps.restartDaemon).toHaveBeenCalledWith("0.1.0-alpha.805")
  })

  it("leaves a matching or dev-mode daemon alone when current", async () => {
    const same = machine({ latest: "0.1.0-alpha.805", daemonVersion: "0.1.0-alpha.805" })
    expect((await runSelfUpdate(same.deps)).outcome).toBe("current")
    expect(same.deps.restartDaemon).not.toHaveBeenCalled()

    const dev = machine({ latest: "0.1.0-alpha.805", daemonVersion: "0.1.0-alpha.804", devMode: true })
    expect((await runSelfUpdate(dev.deps)).outcome).toBe("current")
    expect(dev.deps.runningDaemonVersion).not.toHaveBeenCalled()
  })

  it("starts the daemon again when an interrupted replacement left its launch agent unloaded", async () => {
    // 2026-11-16: an agent ran `ouro up` from inside the daemon; the bootout
    // killed that `ouro up` before it loaded the new plist, and every hourly
    // pass then reported "current" for six days while nothing ran.
    const m = machine({ latest: "0.1.0-alpha.805", daemonVersion: null })
    m.deps.isDaemonReplacementStranded = vi.fn(() => true)

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("current")
    expect(result.summary).toBe("current at 0.1.0-alpha.805 (unreachable: npmjs: socket closed); an interrupted daemon replacement had left nothing running, so started the daemon again and it is healthy")
    expect(m.deps.restartDaemon).toHaveBeenCalledWith("0.1.0-alpha.805")
    expect(m.state).toMatchObject({ outcome: "current" })
  })

  it("reports a failed restart after a stranded replacement without rolling back the version", async () => {
    const m = machine({ latest: "0.1.0-alpha.805", daemonVersion: null })
    m.deps.isDaemonReplacementStranded = vi.fn(() => true)
    vi.mocked(m.deps.restartDaemon).mockResolvedValueOnce({ ok: false, detail: "daemon did not answer after ouro up" })

    const result = await runSelfUpdate(m.deps)

    expect(result.outcome).toBe("current")
    expect(result.summary).toBe("current at 0.1.0-alpha.805 (unreachable: npmjs: socket closed); an interrupted daemon replacement had left nothing running, and starting the daemon again failed: daemon did not answer after ouro up")
    expect(m.current).toBe("0.1.0-alpha.805")
    expect(m.intent).toBeNull()
    expect(m.state?.failedVersions).toEqual([])
  })

  it("says so when the restart after a stranded replacement fails without detail", async () => {
    const m = machine({ latest: "0.1.0-alpha.805", daemonVersion: null })
    m.deps.isDaemonReplacementStranded = vi.fn(() => true)
    vi.mocked(m.deps.restartDaemon).mockResolvedValueOnce({ ok: false })

    const result = await runSelfUpdate(m.deps)

    expect(result.summary).toContain("and starting the daemon again failed: no detail")
  })

  it("leaves a stopped daemon stopped when no replacement was stranded, or in dev mode", async () => {
    const loaded = machine({ latest: "0.1.0-alpha.805", daemonVersion: null })
    loaded.deps.isDaemonReplacementStranded = vi.fn(() => false)
    expect((await runSelfUpdate(loaded.deps)).summary).toBe("current at 0.1.0-alpha.805 (unreachable: npmjs: socket closed)")
    expect(loaded.deps.restartDaemon).not.toHaveBeenCalled()

    const dev = machine({ latest: "0.1.0-alpha.805", daemonVersion: null, devMode: true })
    dev.deps.isDaemonReplacementStranded = vi.fn(() => true)
    expect((await runSelfUpdate(dev.deps)).outcome).toBe("current")
    expect(dev.deps.isDaemonReplacementStranded).not.toHaveBeenCalled()
    expect(dev.deps.restartDaemon).not.toHaveBeenCalled()
  })

  it("does not write state when another pass holds the lock", async () => {
    const m = machine({ locked: true })
    const result = await runSelfUpdate(m.deps)
    expect(result).toEqual({ outcome: "busy", summary: "another ouro self-update is already running" })
    expect(m.deps.writeState).not.toHaveBeenCalled()
  })

  it("releases the lock when a step throws", async () => {
    const m = machine()
    vi.mocked(m.deps.lookupLatest).mockRejectedValueOnce(new Error("boom"))
    await expect(runSelfUpdate(m.deps)).rejects.toThrow("boom")
    expect(m.release).toHaveBeenCalledTimes(1)
  })
})
