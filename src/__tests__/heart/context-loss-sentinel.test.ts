import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { execFileSync, spawn } from "child_process"
import { afterEach, describe, expect, it, vi } from "vitest"

import {
  readFlightRecorderResume,
  recordFlightRecorderEvent,
  writeFlightRecorderResume,
  type FlightRecorderResume,
} from "../../arc/flight-recorder"
import {
  contextLossSentinelPaths,
  deriveContextLossSentinelProviderSignals,
  formatContextLossSentinelJson,
  formatContextLossSentinelText,
  readContextLossSentinelView,
  refreshContextLossSentinel,
  type ContextLossSentinelReceipt,
  type ContextLossSentinelSignal,
} from "../../heart/context-loss-sentinel"
import { contextLossSentinelRepeatsHealth } from "../../heart/daemon/critical-health-notices"
import type { DaemonHealthResult } from "../../heart/daemon/daemon"
import type {
  AgentProviderVisibility,
  ProviderVisibilityLane,
} from "../../heart/provider-visibility"

const tempDirs: string[] = []

function makeAgentRoot(prefix = "context-loss-sentinel-"): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix))
  tempDirs.push(dir)
  writeAgentJson(dir)
  scaffoldDeskRecord(dir)
  writeReadyResume(dir)
  return dir
}

function makeNamedBundleRoot(agentName = "slugger"): string {
  const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "context-loss-sentinel-bundles-"))
  tempDirs.push(bundlesRoot)
  const agentRoot = path.join(bundlesRoot, `${agentName}.ouro`)
  fs.mkdirSync(agentRoot, { recursive: true })
  writeAgentJson(agentRoot)
  scaffoldDeskRecord(agentRoot)
  writeReadyResume(agentRoot)
  return agentRoot
}

function writeAgentJson(dir: string): void {
  fs.writeFileSync(
    path.join(dir, "agent.json"),
    `${JSON.stringify({
      version: 2,
      enabled: true,
      humanFacing: { provider: "minimax", model: "minimax-text-01" },
      agentFacing: { provider: "anthropic", model: "claude-opus-4" },
      phrases: {
        thinking: ["working"],
        tool: ["running tool"],
        followup: ["processing"],
      },
    }, null, 2)}\n`,
    "utf-8",
  )
}

function scaffoldDeskRecord(agentRoot: string): void {
  fs.mkdirSync(path.join(agentRoot, "desk", "_record", "diary", "daily"), { recursive: true })
  fs.mkdirSync(path.join(agentRoot, "desk", "_record", "notes"), { recursive: true })
  fs.writeFileSync(path.join(agentRoot, "desk", "_record", "diary", "facts.jsonl"), "", "utf-8")
  fs.writeFileSync(path.join(agentRoot, "desk", "_record", "diary", "entities.json"), "{}\n", "utf-8")
}

function readyResume(overrides: Partial<FlightRecorderResume> = {}): FlightRecorderResume {
  return {
    schemaVersion: 1,
    hasCompleteState: true,
    canContinue: true,
    missing: [],
    gaps: [],
    currentAsk: {
      value: "keep the Arc updated even if the transcript disappears",
      confidence: "current",
      sourceEventIds: ["fr-ready"],
    },
    nextSafeAction: {
      value: "refresh Sentinel and continue from the latest-ready anchor",
      stopBefore: ["merge"],
      sourceEventIds: ["fr-ready"],
    },
    blockedBecause: [],
    activeObligationIds: [],
    activeReturnObligationIds: [],
    activePacketIds: [],
    openEvolutionCaseIds: [],
    recentClaimIds: [],
    unverifiedClaimIds: [],
    lastSafeCheckpoint: {
      turnId: "turn-ready",
      sessionRef: "codex/session",
      recordedAt: "2026-06-08T20:00:00.000Z",
      sourceEventIds: ["fr-ready"],
    },
    recorderHealth: { status: "ok", issues: [] },
    ...overrides,
  }
}

function writeReadyResume(agentRoot: string, overrides: Partial<FlightRecorderResume> = {}): void {
  writeFlightRecorderResume(agentRoot, readyResume(overrides))
}

function configuredLane(
  lane: "outward" | "inner",
  overrides: Partial<Extract<ProviderVisibilityLane, { status: "configured" }>> = {},
): ProviderVisibilityLane {
  return {
    lane,
    status: "configured",
    provider: lane === "outward" ? "minimax" : "anthropic",
    model: lane === "outward" ? "minimax-text-01" : "claude-opus-4",
    source: "agent.json",
    readiness: { status: "ready", checkedAt: "2026-06-08T20:00:00.000Z" },
    credential: {
      status: "present",
      source: `vault:slugger:providers/${lane}`,
      revision: `rev-${lane}`,
    },
    warnings: [],
    ...overrides,
  }
}

function unconfiguredLane(lane: "outward" | "inner"): ProviderVisibilityLane {
  return {
    lane,
    status: "unconfigured",
    provider: "unconfigured",
    model: "-",
    source: "missing",
    readiness: { status: "unknown", reason: `${lane} lane is not configured` },
    credential: {
      status: "missing",
      repairCommand: `ouro use --agent slugger --lane ${lane} --provider <provider> --model <model>`,
    },
    repairCommand: `ouro use --agent slugger --lane ${lane} --provider <provider> --model <model>`,
    reason: `${lane} lane is not configured`,
    warnings: [],
  }
}

function providerVisibility(lanes: ProviderVisibilityLane[] = [
  configuredLane("outward"),
  configuredLane("inner"),
]): AgentProviderVisibility {
  return { agentName: "slugger", lanes }
}

function okHealth(): DaemonHealthResult[] {
  return [
    { name: "agent-processes", status: "ok", message: "all managed agents running" },
    { name: "cron-health", status: "ok", message: "cron jobs are healthy" },
    { name: "disk-space", status: "ok", message: "disk usage healthy (10%)" },
  ]
}

function signal(receiptSignals: ContextLossSentinelSignal[], id: string): ContextLossSentinelSignal {
  const found = receiptSignals.find((entry) => entry.id === id)
  expect(found, `expected Sentinel signal ${id}`).toBeTruthy()
  return found!
}

function sentinelFileSnapshot(rootDir: string): Record<string, string> {
  const files: Record<string, string> = {}
  function visit(dir: string): void {
    if (!fs.existsSync(dir)) return
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const absolute = path.join(dir, entry.name)
      if (entry.isDirectory()) {
        visit(absolute)
      } else if (entry.isFile()) {
        files[path.relative(rootDir, absolute)] = fs.readFileSync(absolute, "utf-8")
      }
    }
  }
  visit(rootDir)
  return files
}

function sentinelFileMetadataSnapshot(rootDir: string): Record<string, { mtimeMs: number; size: number }> {
  const files: Record<string, { mtimeMs: number; size: number }> = {}
  function visit(dir: string): void {
    if (!fs.existsSync(dir)) return
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const absolute = path.join(dir, entry.name)
      if (entry.isDirectory()) {
        visit(absolute)
      } else if (entry.isFile()) {
        const stat = fs.statSync(absolute)
        files[path.relative(rootDir, absolute)] = {
          mtimeMs: stat.mtimeMs,
          size: stat.size,
        }
      }
    }
  }
  visit(rootDir)
  return files
}

function sentinelReceiptDetailFileNames(agentRoot: string): string[] {
  const paths = contextLossSentinelPaths(agentRoot)
  if (!fs.existsSync(paths.receiptsDir)) return []
  return fs.readdirSync(paths.receiptsDir)
    .filter((entry) => entry.endsWith(".json"))
    .sort()
}

function copySentinelReceipt(
  seed: ContextLossSentinelReceipt,
  id: string,
  generatedAt: string,
): ContextLossSentinelReceipt {
  return {
    ...seed,
    id,
    generatedAt,
    receiptLocator: `arc/flight-recorder/context-loss-sentinel/receipts/${id}.json`,
    sourceLocators: seed.sourceLocators.map((locator) => (
      locator === seed.receiptLocator
        ? `arc/flight-recorder/context-loss-sentinel/receipts/${id}.json`
        : locator
    )),
  }
}

function sentinelWatermarkPath(agentRoot: string): string {
  return path.join(agentRoot, "state", "arc", "context-loss-sentinel-watermark.json")
}

function runChildVitest(testPath: string, env: Record<string, string>): Promise<void> {
  const repoRoot = process.cwd()
  const vitestBin = path.join(repoRoot, "node_modules", "vitest", "vitest.mjs")
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [
      vitestBin,
      "run",
      testPath,
      "--config",
      path.join(repoRoot, "vitest.config.ts"),
      "--pool",
      "forks",
    ], {
      cwd: repoRoot,
      env: { ...process.env, ...env },
      stdio: ["ignore", "pipe", "pipe"],
    })
    let stdout = ""
    let stderr = ""
    child.stdout.on("data", (chunk) => {
      stdout += String(chunk)
    })
    child.stderr.on("data", (chunk) => {
      stderr += String(chunk)
    })
    child.on("error", reject)
    child.on("close", (code) => {
      if (code === 0) {
        resolve()
        return
      }
      reject(new Error(`child Vitest exited ${code}\nSTDOUT:\n${stdout}\nSTDERR:\n${stderr}`))
    })
  })
}

function commitBundleBaseline(agentRoot: string): void {
  fs.writeFileSync(path.join(agentRoot, ".gitignore"), "state/\n", "utf-8")
  execFileSync("git", ["init", "--initial-branch=main"], { cwd: agentRoot, stdio: "pipe" })
  execFileSync("git", ["config", "user.email", "test@example.test"], { cwd: agentRoot, stdio: "pipe" })
  execFileSync("git", ["config", "user.name", "Test"], { cwd: agentRoot, stdio: "pipe" })
  execFileSync("git", ["add", "-A"], { cwd: agentRoot, stdio: "pipe" })
  execFileSync("git", ["commit", "-m", "baseline"], { cwd: agentRoot, stdio: "pipe" })
}

function trackEmptyFlightRecorderDay(agentRoot: string, day = "2026-06-08"): void {
  const eventsDir = path.join(agentRoot, "arc", "flight-recorder", "events")
  fs.mkdirSync(eventsDir, { recursive: true })
  const eventPath = path.join(eventsDir, `${day}.jsonl`)
  if (!fs.existsSync(eventPath)) fs.writeFileSync(eventPath, "", "utf-8")
}

function appendSentinelFlightRecorderEvent(
  agentRoot: string,
  event: { id: string; recordedAt: string; receiptId: string },
): void {
  const eventsDir = path.join(agentRoot, "arc", "flight-recorder", "events")
  fs.mkdirSync(eventsDir, { recursive: true })
  fs.appendFileSync(
    path.join(eventsDir, `${event.recordedAt.slice(0, 10)}.jsonl`),
    `${JSON.stringify({
      schemaVersion: 1,
      id: event.id,
      kind: "agent_note",
      recordedAt: event.recordedAt,
      summary: "context-loss Sentinel checkpoint event",
      blockedBecause: [],
      producedRefs: [{
        kind: "arc",
        locator: `arc/flight-recorder/context-loss-sentinel/receipts/${event.receiptId}.json`,
      }],
      meta: {
        source: "context-loss-sentinel",
        receiptId: event.receiptId,
        resolution: "blocked-signals-recovered",
      },
    })}\n`,
    "utf-8",
  )
}

function appendSentinelBlockerEvent(
  agentRoot: string,
  event: { id: string; recordedAt: string; receiptId: string },
): void {
  const eventsDir = path.join(agentRoot, "arc", "flight-recorder", "events")
  fs.mkdirSync(eventsDir, { recursive: true })
  fs.appendFileSync(
    path.join(eventsDir, `${event.recordedAt.slice(0, 10)}.jsonl`),
    `${JSON.stringify({
      schemaVersion: 1,
      id: event.id,
      kind: "blocker_detected",
      recordedAt: event.recordedAt,
      summary: "context-loss Sentinel blocked recovery",
      blockedBecause: ["context-loss Sentinel blocked: provider:outward: unavailable"],
      producedRefs: [{
        kind: "arc",
        locator: `arc/flight-recorder/context-loss-sentinel/receipts/${event.receiptId}.json`,
      }],
      meta: {
        source: "context-loss-sentinel",
        receiptId: event.receiptId,
      },
    })}\n`,
    "utf-8",
  )
}

afterEach(() => {
  vi.useRealTimers()
  for (const dir of tempDirs.splice(0)) {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

describe("context-loss Sentinel core", () => {
  it("names the signals that blocked it instead of claiming recovery failed", async () => {
    const agentRoot = makeAgentRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-blocked-by-health",
      providerVisibility: providerVisibility(),
      daemonHealthResults: [
        ...okHealth().filter((result) => result.name !== "disk-space"),
        { name: "disk-space", status: "critical", message: "disk space critical (2.1 GB free, 99% used)" },
      ],
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(receipt.verdict).toBe("blocked")
    expect(receipt.summary).toBe(
      "blocked by daemon:disk-space (disk space critical (2.1 GB free, 99% used)); repair it or continue from latest-ready",
    )
    expect(receipt.summary).not.toContain("deterministic recovery failed")
  })

  it("persists latest, history, receipt files, and latest-ready for a ready deterministic refresh", async () => {
    const agentRoot = makeAgentRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-ready",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(receipt).toMatchObject({
      schemaVersion: 1,
      id: "sentinel-ready",
      agent: "slugger",
      trigger: "post_turn",
      generatedAt: "2026-06-08T20:10:00.000Z",
      verdict: "ready",
      recoveryAnchor: {
        kind: "flight-recorder",
        currentAsk: "keep the Arc updated even if the transcript disappears",
        nextSafeAction: "refresh Sentinel and continue from the latest-ready anchor",
        flightRecorderLatestLocator: "arc/flight-recorder/latest.json",
      },
      gauntlet: {
        verdict: "ready",
        scorePercentage: 100,
        failedChecks: [],
        warnedChecks: [],
      },
      receiptLocator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-ready.json",
      latestReadyLocator: "arc/flight-recorder/context-loss-sentinel/latest-ready.json",
    })
    expect(receipt.sourceLocators).toEqual(expect.arrayContaining([
      "arc/flight-recorder/latest.json",
      "arc/flight-recorder/context-loss-sentinel/latest.json",
      "arc/flight-recorder/context-loss-sentinel/latest-ready.json",
      "arc/flight-recorder/context-loss-sentinel/history/2026-06-08.jsonl",
      "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-ready.json",
    ]))
    expect(receipt.signals.map((entry) => entry.id)).toEqual(expect.arrayContaining([
      "gauntlet:context-loss",
      "provider:outward",
      "provider:inner",
      "bundle:git",
    ]))

    const paths = contextLossSentinelPaths(agentRoot)
    expect(JSON.parse(fs.readFileSync(paths.latest, "utf-8")).id).toBe("sentinel-ready")
    expect(JSON.parse(fs.readFileSync(paths.latestReady, "utf-8")).id).toBe("sentinel-ready")
    expect(JSON.parse(fs.readFileSync(path.join(paths.receiptsDir, "sentinel-ready.json"), "utf-8")).id).toBe("sentinel-ready")
    expect(fs.readFileSync(path.join(paths.historyDir, "2026-06-08.jsonl"), "utf-8")).toContain("sentinel-ready")

    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latest?.id).toBe("sentinel-ready")
    expect(view.latestReady?.id).toBe("sentinel-ready")
    expect(view.history.map((entry) => entry.id)).toEqual(["sentinel-ready"])
    expect(view.degraded.issues).toEqual([])

    const rendered = formatContextLossSentinelText(view)
    expect(rendered).toContain("Recovery Sentinel - slugger")
    expect(rendered).toContain("verdict: ready")
    expect(rendered).toContain("latest-ready: arc/flight-recorder/context-loss-sentinel/latest-ready.json")
    expect(rendered).toContain("provider:outward")
    expect(formatContextLossSentinelText({ ...view, degraded: { issues: ["latest-ready.json stale"] } }))
      .toContain("degraded: latest-ready.json stale")

    const json = formatContextLossSentinelJson(view)
    expect(JSON.parse(json)).toMatchObject({
      schemaVersion: 1,
      latest: { id: "sentinel-ready", verdict: "ready" },
      latestReady: { id: "sentinel-ready", verdict: "ready" },
      history: [{ id: "sentinel-ready" }],
      degraded: { issues: [] },
    })

    const mtimes = [paths.latest, paths.latestReady, path.join(paths.receiptsDir, "sentinel-ready.json")]
      .map((filePath) => [filePath, fs.statSync(filePath).mtimeMs] as const)
    readContextLossSentinelView(agentRoot, { limit: 5 })
    formatContextLossSentinelText(view)
    formatContextLossSentinelJson(view)
    expect(mtimes.map(([filePath, mtime]) => [filePath, fs.statSync(filePath).mtimeMs])).toEqual(mtimes)
  })

  it("prunes old receipt detail files while keeping the day's Sentinel history", async () => {
    const agentRoot = makeAgentRoot()
    const seed = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-retention-seed",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    const historyPath = path.join(paths.historyDir, "2026-06-08.jsonl")
    fs.writeFileSync(path.join(paths.receiptsDir, "README.txt"), "ignored by retention\n", "utf-8")

    for (let index = 0; index < 520; index += 1) {
      const id = `sentinel-retention-old-${String(index).padStart(3, "0")}`
      const generatedAt = new Date(Date.parse("2026-06-08T20:11:00.000Z") + index * 1_000).toISOString()
      const receipt = copySentinelReceipt(seed, id, generatedAt)
      const receiptPath = path.join(paths.receiptsDir, `${id}.json`)
      fs.writeFileSync(receiptPath, `${JSON.stringify(receipt, null, 2)}\n`, "utf-8")
      fs.utimesSync(receiptPath, new Date(generatedAt), new Date(generatedAt))
      fs.appendFileSync(historyPath, `${JSON.stringify(receipt)}\n`, "utf-8")
    }

    const malformedPath = path.join(paths.receiptsDir, "sentinel-retention-malformed.json")
    fs.writeFileSync(malformedPath, "{", "utf-8")
    fs.utimesSync(malformedPath, new Date("2026-06-08T20:10:30.000Z"), new Date("2026-06-08T20:10:30.000Z"))
    const wrongShapePath = path.join(paths.receiptsDir, "sentinel-retention-wrong-shape.json")
    fs.writeFileSync(wrongShapePath, "[]\n", "utf-8")
    fs.utimesSync(wrongShapePath, new Date("2026-06-08T20:10:31.000Z"), new Date("2026-06-08T20:10:31.000Z"))

    // Listed but gone by the time it is read, as when another process prunes at the same moment.
    fs.symlinkSync(path.join(paths.receiptsDir, "nowhere"), path.join(paths.receiptsDir, "sentinel-retention-vanished.json"))

    const pruned = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "manual_cli",
      now: () => new Date("2026-06-08T20:30:00.000Z"),
      createReceiptId: () => "sentinel-retention-new",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(pruned.id).toBe("sentinel-retention-new")
    const detailFiles = sentinelReceiptDetailFileNames(agentRoot)
    expect(detailFiles).toHaveLength(512)
    expect(detailFiles).toContain("sentinel-retention-new.json")
    expect(detailFiles).toContain("sentinel-retention-old-519.json")
    expect(detailFiles).not.toContain("sentinel-retention-old-000.json")
    expect(detailFiles).not.toContain("sentinel-retention-malformed.json")
    expect(detailFiles).not.toContain("sentinel-retention-wrong-shape.json")
    expect(fs.existsSync(path.join(paths.receiptsDir, "README.txt"))).toBe(true)

    const view = readContextLossSentinelView(agentRoot, { limit: 600 })
    expect(view.latest?.id).toBe("sentinel-retention-new")
    expect(view.latestReady?.id).toBe("sentinel-retention-new")
    expect(view.history.map((entry) => entry.id)).toContain("sentinel-retention-old-000")
    expect(view.history.at(-1)?.id).toBe("sentinel-retention-new")
  })

  describe("history retention", () => {
    const refreshAt = (agentRoot: string, at: string, id: string) => refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date(at),
      createReceiptId: () => id,
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    /** An agent whose history holds `days`, a count of made-up receipts for each day. */
    async function agentWithHistory(days: Record<string, number>) {
      const seed = await refreshAt(makeAgentRoot(), "2026-06-01T00:00:00.000Z", "sentinel-history-seed")
      const agentRoot = makeAgentRoot()
      const { historyDir } = contextLossSentinelPaths(agentRoot)
      fs.mkdirSync(historyDir, { recursive: true })
      for (const [day, count] of Object.entries(days)) {
        const start = Date.parse(`${day}T00:00:00.000Z`)
        const lines = Array.from({ length: count }, (_, index) => JSON.stringify(copySentinelReceipt(
          seed,
          `sentinel-${day}-${index}`,
          new Date(start + index * 60_000).toISOString(),
        )))
        fs.writeFileSync(path.join(historyDir, `${day}.jsonl`), `${lines.join("\n")}\n`, "utf-8")
      }
      return { agentRoot, historyDir }
    }

    const latestIds = (agentRoot: string, limit: number) => (
      readContextLossSentinelView(agentRoot, { limit }).history.map((entry) => entry.id)
    )

    it("clears whole old days once newer ones hold as many receipts as are kept in detail", async () => {
      const { agentRoot, historyDir } = await agentWithHistory({
        "2026-04-10": 600,
        "2026-06-05": 3,
        "2026-06-06": 300,
        "2026-06-07": 400,
      })
      fs.writeFileSync(path.join(historyDir, "2026-notes.jsonl"), "", "utf-8")
      const before = latestIds(agentRoot, 600)

      await refreshAt(agentRoot, "2026-06-08T00:01:00.000Z", "sentinel-after-midnight")

      expect(fs.readdirSync(historyDir).sort()).toEqual([
        "2026-06-06.jsonl",
        "2026-06-07.jsonl",
        "2026-06-08.jsonl",
        "2026-notes.jsonl",
      ])
      expect(latestIds(agentRoot, 601)).toEqual([...before, "sentinel-after-midnight"])
    })

    it("keeps every day while they hold fewer receipts than that", async () => {
      const { agentRoot, historyDir } = await agentWithHistory({ "2026-04-10": 5, "2026-06-07": 510 })

      await refreshAt(agentRoot, "2026-06-08T00:01:00.000Z", "sentinel-few")

      expect(fs.readdirSync(historyDir).sort()).toEqual(["2026-04-10.jsonl", "2026-06-07.jsonl", "2026-06-08.jsonl"])
    })

    it("never clears the day it just wrote to, even when a wrong clock left later days full", async () => {
      const { agentRoot, historyDir } = await agentWithHistory({ "2026-06-07": 2, "2027-01-01": 600 })

      await refreshAt(agentRoot, "2026-06-08T00:01:00.000Z", "sentinel-clock-put-right")

      expect(fs.readdirSync(historyDir).sort()).toEqual(["2026-06-08.jsonl", "2027-01-01.jsonl"])
    })

    it("reads on when another process clears a day between the listing and the read", async () => {
      const { agentRoot, historyDir } = await agentWithHistory({ "2026-06-06": 2 })
      fs.symlinkSync(path.join(historyDir, "nowhere"), path.join(historyDir, "2026-06-07.jsonl"))

      await refreshAt(agentRoot, "2026-06-08T00:01:00.000Z", "sentinel-day-vanished")

      const view = readContextLossSentinelView(agentRoot)
      expect(view.history.map((entry) => entry.id)).toEqual(["sentinel-2026-06-06-0", "sentinel-2026-06-06-1", "sentinel-day-vanished"])
      expect(view.degraded.issues).toEqual([])
    })

    it("saves the receipt and clears the other old days when one can't be read or cleared", async () => {
      const { agentRoot, historyDir } = await agentWithHistory({ "2026-04-10": 5, "2026-06-06": 600 })
      fs.mkdirSync(path.join(historyDir, "2026-04-11.jsonl"))
      fs.mkdirSync(path.join(historyDir, "2026-06-07.jsonl"))

      const receipt = await refreshAt(agentRoot, "2026-06-08T00:01:00.000Z", "sentinel-past-bad-days")

      expect(receipt.id).toBe("sentinel-past-bad-days")
      expect(fs.readdirSync(historyDir).sort()).toEqual([
        "2026-04-11.jsonl",
        "2026-06-06.jsonl",
        "2026-06-07.jsonl",
        "2026-06-08.jsonl",
      ])
    })

    it("still says so when a day is there but can't be read", async () => {
      const { agentRoot, historyDir } = await agentWithHistory({})
      fs.mkdirSync(path.join(historyDir, "2026-06-07.jsonl"))

      expect(() => readContextLossSentinelView(agentRoot)).toThrow("EISDIR")
    })
  })

  it("coalesces unchanged periodic daemon-health refreshes without rewriting Sentinel files", async () => {
    const agentRoot = makeAgentRoot()
    const first = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-health-first",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    const before = sentinelFileSnapshot(paths.rootDir)
    const beforeMetadata = sentinelFileMetadataSnapshot(paths.rootDir)

    const second = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-second",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(first.id).toBe("sentinel-health-first")
    expect(second.id).toBe("sentinel-health-first")
    expect(sentinelFileSnapshot(paths.rootDir)).toEqual(before)
    expect(sentinelFileMetadataSnapshot(paths.rootDir)).toEqual(beforeMetadata)
    expect(JSON.parse(fs.readFileSync(sentinelWatermarkPath(agentRoot), "utf-8"))).toMatchObject({
      latest: {
        generatedAt: "2026-06-08T20:11:00.000Z",
        id: "sentinel-health-second",
      },
      latestReady: {
        generatedAt: "2026-06-08T20:11:00.000Z",
        id: "sentinel-health-second",
      },
    })
    expect(fs.existsSync(path.join(paths.receiptsDir, "sentinel-health-second.json"))).toBe(false)
    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latest?.id).toBe("sentinel-health-first")
    expect(view.latestReady?.id).toBe("sentinel-health-first")
    expect(view.history.map((entry) => entry.id)).toEqual(["sentinel-health-first"])
  })

  it("coalesces daemon-health refreshes when only previous Sentinel artifacts are dirty", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-health-first",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    const before = sentinelFileSnapshot(paths.rootDir)
    const beforeMetadata = sentinelFileMetadataSnapshot(paths.rootDir)

    const coalesced = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-self-dirty",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: [
          " M arc/flight-recorder/context-loss-sentinel/history/2026-06-08.jsonl",
          " M arc/flight-recorder/context-loss-sentinel/latest.json",
          "?? arc/flight-recorder/context-loss-sentinel/receipts/sentinel-health-first.json",
          "R  arc/flight-recorder/context-loss-sentinel/latest-old.json -> arc/flight-recorder/context-loss-sentinel/latest.json",
        ].join("\n"),
      }),
    })

    expect(coalesced.id).toBe("sentinel-health-first")
    expect(sentinelFileSnapshot(paths.rootDir)).toEqual(before)
    expect(sentinelFileMetadataSnapshot(paths.rootDir)).toEqual(beforeMetadata)
    expect(fs.existsSync(path.join(paths.receiptsDir, "sentinel-health-self-dirty.json"))).toBe(false)
    expect(JSON.parse(fs.readFileSync(sentinelWatermarkPath(agentRoot), "utf-8"))).toMatchObject({
      latest: {
        generatedAt: "2026-06-08T20:11:00.000Z",
        id: "sentinel-health-self-dirty",
      },
      latestReady: {
        generatedAt: "2026-06-08T20:11:00.000Z",
        id: "sentinel-health-self-dirty",
      },
    })
  })

  it("keeps mixed-source rename dirt visible even when the target is Sentinel-owned", async () => {
    const agentRoot = makeAgentRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-mixed-rename-dirty",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: "R  agent.json -> arc/flight-recorder/context-loss-sentinel/latest.json",
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      severity: "warn",
      verdictImpact: "watch",
      summary: "bundle has 1 uncommitted git status entry",
      meta: {
        dirtyEntries: ["R  agent.json -> arc/flight-recorder/context-loss-sentinel/latest.json"],
      },
    })
  })

  it("keeps quoted backslash sibling paths visible instead of treating them as Sentinel-owned", async () => {
    const agentRoot = makeAgentRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-backslash-sibling-dirty",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: '?? "arc/flight-recorder/context-loss-sentinel\\\\evil"',
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      severity: "warn",
      verdictImpact: "watch",
      summary: "bundle has 1 uncommitted git status entry",
      meta: {
        dirtyEntries: ['?? "arc/flight-recorder/context-loss-sentinel\\\\evil"'],
      },
    })
  })

  it("keeps quoted arrow sibling paths visible instead of splitting them as Sentinel renames", async () => {
    const agentRoot = makeAgentRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-arrow-sibling-dirty",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: '?? "arc/flight-recorder/context-loss-sentinel -> arc/flight-recorder/context-loss-sentinel/evil"',
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      severity: "warn",
      verdictImpact: "watch",
      summary: "bundle has 1 uncommitted git status entry",
      meta: {
        dirtyEntries: ['?? "arc/flight-recorder/context-loss-sentinel -> arc/flight-recorder/context-loss-sentinel/evil"'],
      },
    })
  })

  it("keeps quoted mixed-source rename dirt visible when only the arrow target is Sentinel-owned", async () => {
    const agentRoot = makeAgentRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-quoted-rename-dirty",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: 'R  "arc/flight-recorder/context-loss-sentinel -> scratch" -> arc/flight-recorder/context-loss-sentinel/latest.json',
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      severity: "warn",
      verdictImpact: "watch",
      summary: "bundle has 1 uncommitted git status entry",
      meta: {
        dirtyEntries: ['R  "arc/flight-recorder/context-loss-sentinel -> scratch" -> arc/flight-recorder/context-loss-sentinel/latest.json'],
      },
    })
  })

  it("keeps real bundle dirt visible while ignoring Sentinel-owned daemon-health dirt", async () => {
    const agentRoot = makeAgentRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-real-dirty",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: [
          " M arc/flight-recorder/context-loss-sentinel/latest.json",
          "?? arc/flight-recorder/context-loss-sentinel/receipts/sentinel-health-first.json",
          " M agent.json",
        ].join("\n"),
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      severity: "warn",
      verdictImpact: "watch",
      summary: "bundle has 1 uncommitted git status entry",
      meta: {
        dirtyEntries: [" M agent.json"],
      },
    })
  })

  it("treats fresh runtime writes as in-flight on daemon-health refreshes", async () => {
    const agentRoot = makeAgentRoot()
    const now = new Date("2026-06-08T20:11:00.000Z")
    fs.mkdirSync(path.join(agentRoot, "arc", "flight-recorder", "habit-receipts"), { recursive: true })
    const receiptPath = path.join(agentRoot, "arc", "flight-recorder", "habit-receipts", "heartbeat-1.json")
    fs.writeFileSync(receiptPath, "{}\n", "utf-8")
    const fiveMinutesAgo = new Date(now.getTime() - 5 * 60 * 1000)
    fs.utimesSync(receiptPath, fiveMinutesAgo, fiveMinutesAgo)

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => now,
      createReceiptId: () => "sentinel-health-in-flight",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "?? arc/flight-recorder/habit-receipts/heartbeat-1.json" }),
    })

    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "pass",
      verdictImpact: "none",
      summary: "bundle has 1 fresh uncommitted change waiting for the next sync",
      meta: { inFlightEntries: 1 },
    })
  })

  it("warns about uncommitted bundle changes once they outlive the sync grace window", async () => {
    const agentRoot = makeAgentRoot()
    const now = new Date("2026-06-08T20:11:00.000Z")
    const freshPath = path.join(agentRoot, "fresh.md")
    const stalePath = path.join(agentRoot, "stale.md")
    fs.writeFileSync(freshPath, "fresh\n", "utf-8")
    fs.writeFileSync(stalePath, "stale\n", "utf-8")
    const tenMinutesAgo = new Date(now.getTime() - 10 * 60 * 1000)
    const twoHoursAgo = new Date(now.getTime() - 2 * 60 * 60 * 1000)
    fs.utimesSync(freshPath, tenMinutesAgo, tenMinutesAgo)
    fs.utimesSync(stalePath, twoHoursAgo, twoHoursAgo)

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => now,
      createReceiptId: () => "sentinel-health-stale",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: " M fresh.md\n M stale.md" }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      summary: "bundle has 1 uncommitted git status entry",
      meta: { dirtyEntries: [" M stale.md"], inFlightEntries: 1 },
    })
  })

  it("dates a deletion by its directory and keeps undatable changes visible", async () => {
    const agentRoot = makeAgentRoot()
    const now = new Date("2026-06-08T20:11:00.000Z")
    fs.mkdirSync(path.join(agentRoot, "notes"), { recursive: true })
    const minuteAgo = new Date(now.getTime() - 60 * 1000)
    fs.utimesSync(path.join(agentRoot, "notes"), minuteAgo, minuteAgo)

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => now,
      createReceiptId: () => "sentinel-health-deletions",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: " D notes/gone.md\n D missing-dir/gone.md" }),
    })

    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      meta: { dirtyEntries: [" D missing-dir/gone.md"], inFlightEntries: 1 },
    })
  })

  it("dates a fresh rename by its oldest side against the real clock", async () => {
    const agentRoot = makeAgentRoot()
    fs.writeFileSync(path.join(agentRoot, "renamed.md"), "moved\n", "utf-8")

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      createReceiptId: () => "sentinel-health-fresh-rename",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "R  original.md -> renamed.md\n?? renamed.md" }),
    })

    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "pass",
      summary: "bundle has 2 fresh uncommitted changes waiting for the next sync",
      meta: { inFlightEntries: 2 },
    })
  })

  it("keeps manual refresh strict about fresh bundle changes", async () => {
    const agentRoot = makeAgentRoot()
    const freshPath = path.join(agentRoot, "fresh.md")
    fs.writeFileSync(freshPath, "fresh\n", "utf-8")

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "manual_cli",
      createReceiptId: () => "sentinel-manual-fresh",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: " M fresh.md" }),
    })

    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      meta: { dirtyEntries: [" M fresh.md"] },
    })
  })

  it("keeps manual refresh strict about Sentinel-owned bundle dirt", async () => {
    const agentRoot = makeAgentRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "manual_cli",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-manual-self-dirty",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: [
          " M arc/flight-recorder/context-loss-sentinel/latest.json",
          "?? arc/flight-recorder/context-loss-sentinel/receipts/sentinel-health-first.json",
        ].join("\n"),
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      severity: "warn",
      verdictImpact: "watch",
      summary: "bundle has 2 uncommitted git status entries",
    })
  })

  it("uses full untracked git status expansion for default daemon-health bundle checks", async () => {
    const repoRoot = fs.mkdtempSync(path.join(os.tmpdir(), "context-loss-sentinel-git-status-"))
    tempDirs.push(repoRoot)
    execFileSync("git", ["init"], { cwd: repoRoot, stdio: "ignore" })
    fs.mkdirSync(path.join(repoRoot, "arc", "flight-recorder", "context-loss-sentinel", "receipts"), { recursive: true })
    fs.writeFileSync(
      path.join(repoRoot, "arc", "flight-recorder", "context-loss-sentinel", "receipts", "sentinel-existing.json"),
      "{}\n",
      "utf-8",
    )

    const defaultStatus = execFileSync("git", ["status", "--porcelain"], { cwd: repoRoot, encoding: "utf-8" })
    const expandedStatus = execFileSync("git", ["status", "--porcelain=v1", "-uall"], { cwd: repoRoot, encoding: "utf-8" })

    expect(defaultStatus).toBe("?? arc/\n")
    expect(expandedStatus).toBe("?? arc/flight-recorder/context-loss-sentinel/receipts/sentinel-existing.json\n")
  })

  it("reads the bundle's git status without writing the index, so a sync beside it can take the index lock", async () => {
    const agentRoot = makeAgentRoot()
    const git = (...args: string[]) => execFileSync("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", ...args], { cwd: agentRoot, stdio: "pipe" })
    git("init")
    fs.writeFileSync(path.join(agentRoot, "tracked.md"), "same\n", "utf-8")
    git("add", "tracked.md")
    git("commit", "-q", "-m", "first")
    // Same content under another mtime: a plain `git status` rewrites the index to remember it.
    fs.utimesSync(path.join(agentRoot, "tracked.md"), new Date("2026-01-01T00:00:00.000Z"), new Date("2026-01-01T00:00:00.000Z"))
    const index = path.join(agentRoot, ".git", "index")
    const before = fs.readFileSync(index)

    await refreshContextLossSentinel("slugger", agentRoot, { trigger: "daemon_health", providerVisibility: providerVisibility(), daemonHealthResults: okHealth() })

    expect(fs.readFileSync(index).equals(before)).toBe(true)
    // Some machines set GIT_OPTIONAL_LOCKS=0, which would stop this plain status writing too.
    execFileSync("git", ["status"], { cwd: agentRoot, stdio: "pipe", env: { ...process.env, GIT_OPTIONAL_LOCKS: "1" } })
    expect(fs.readFileSync(index).equals(before)).toBe(false)
  })

  it("discounts context-loss Sentinel-authored flight-recorder dirt during daemon-health bundle checks", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-self-recorder-ready-anchor",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    trackEmptyFlightRecorderDay(agentRoot)
    commitBundleBaseline(agentRoot)
    recordFlightRecorderEvent(agentRoot, {
      id: "fr-sentinel-self-recorder-blocker",
      kind: "blocker_detected",
      recordedAt: "2026-06-08T20:11:00.000Z",
      summary: "context-loss Sentinel blocked recovery",
      blockedBecause: ["context-loss Sentinel blocked: sense:sense-probe:mcp-canary:slugger: timeout"],
      producedRefs: [{
        kind: "arc",
        locator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-self-recorder-blocked.json",
      }],
      meta: {
        source: "context-loss-sentinel",
        receiptId: "sentinel-self-recorder-blocked",
      },
    })

    const recovered = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-self-recorder-recovered",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
    })

    expect(recovered.verdict).toBe("ready")
    expect(signal(recovered.signals, "bundle:git")).toMatchObject({
      status: "pass",
      verdictImpact: "none",
    })
    expect(readFlightRecorderResume(agentRoot).blockedBecause).toEqual([])

    const stabilized = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:13:00.000Z"),
      createReceiptId: () => "sentinel-self-recorder-stabilized",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
    })

    expect(stabilized.verdict).toBe("ready")
    expect(signal(stabilized.signals, "bundle:git")).toMatchObject({
      status: "pass",
      verdictImpact: "none",
    })

    const paths = contextLossSentinelPaths(agentRoot)
    const before = sentinelFileSnapshot(paths.rootDir)
    const beforeMetadata = sentinelFileMetadataSnapshot(paths.rootDir)
    const coalesced = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:14:00.000Z"),
      createReceiptId: () => "sentinel-self-recorder-coalesced",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
    })

    expect(coalesced.id).toBe(stabilized.id)
    expect(sentinelFileSnapshot(paths.rootDir)).toEqual(before)
    expect(sentinelFileMetadataSnapshot(paths.rootDir)).toEqual(beforeMetadata)
    expect(fs.existsSync(path.join(paths.receiptsDir, "sentinel-self-recorder-coalesced.json"))).toBe(false)
  })

  it("keeps mixed replacement flight-recorder event dirt visible during daemon-health checks", async () => {
    const agentRoot = makeAgentRoot()
    const eventsDir = path.join(agentRoot, "arc", "flight-recorder", "events")
    fs.mkdirSync(eventsDir, { recursive: true })
    fs.writeFileSync(
      path.join(eventsDir, "2026-06-08.jsonl"),
      `${JSON.stringify({
        schemaVersion: 1,
        id: "fr-human-baseline",
        kind: "agent_note",
        recordedAt: "2026-06-08T20:15:00.000Z",
        summary: "ordinary baseline event",
        meta: { source: "human" },
      })}\n`,
      "utf-8",
    )
    commitBundleBaseline(agentRoot)
    fs.writeFileSync(
      path.join(eventsDir, "2026-06-08.jsonl"),
      `${JSON.stringify({
        schemaVersion: 1,
        id: "fr-sentinel-replaced-ordinary-line",
        kind: "agent_note",
        recordedAt: "2026-06-08T20:16:00.000Z",
        summary: "context-loss Sentinel event cannot hide replaced ordinary history",
        producedRefs: [{
          kind: "arc",
          locator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-replaced.json",
        }],
        meta: {
          source: "context-loss-sentinel",
          receiptId: "sentinel-replaced",
        },
      })}\n`,
      "utf-8",
    )

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:17:00.000Z"),
      createReceiptId: () => "sentinel-mixed-replacement-visible",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: [" M arc/flight-recorder/events/2026-06-08.jsonl"],
      },
    })
  })

  it("keeps flight-recorder event dirt visible when existing history is changed before Sentinel appends", async () => {
    const agentRoot = makeAgentRoot()
    const eventsDir = path.join(agentRoot, "arc", "flight-recorder", "events")
    fs.mkdirSync(eventsDir, { recursive: true })
    fs.writeFileSync(
      path.join(eventsDir, "2026-06-08.jsonl"),
      `${JSON.stringify({
        schemaVersion: 1,
        id: "fr-human-prefix-baseline",
        kind: "agent_note",
        recordedAt: "2026-06-08T20:17:30.000Z",
        summary: "ordinary prefix baseline event",
        meta: { source: "human" },
      })}\n`,
      "utf-8",
    )
    commitBundleBaseline(agentRoot)
    fs.writeFileSync(
      path.join(eventsDir, "2026-06-08.jsonl"),
      [
        JSON.stringify({
          schemaVersion: 1,
          id: "fr-human-prefix-changed",
          kind: "agent_note",
          recordedAt: "2026-06-08T20:17:30.000Z",
          summary: "ordinary prefix was changed before Sentinel appended",
          meta: { source: "human" },
        }),
        JSON.stringify({
          schemaVersion: 1,
          id: "fr-sentinel-after-prefix-change",
          kind: "agent_note",
          recordedAt: "2026-06-08T20:18:00.000Z",
          summary: "context-loss Sentinel append cannot hide prior content changes",
          producedRefs: [{
            kind: "arc",
            locator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-after-prefix-change.json",
          }],
          meta: {
            source: "context-loss-sentinel",
            receiptId: "sentinel-after-prefix-change",
          },
        }),
      ].join("\n") + "\n",
      "utf-8",
    )

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:18:30.000Z"),
      createReceiptId: () => "sentinel-prefix-change-visible",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: [" M arc/flight-recorder/events/2026-06-08.jsonl"],
      },
    })
  })

  it("keeps staged Sentinel flight-recorder event dirt visible during daemon-health checks", async () => {
    const agentRoot = makeAgentRoot()
    trackEmptyFlightRecorderDay(agentRoot)
    commitBundleBaseline(agentRoot)
    fs.appendFileSync(
      path.join(agentRoot, "arc", "flight-recorder", "events", "2026-06-08.jsonl"),
      `${JSON.stringify({
        schemaVersion: 1,
        id: "fr-sentinel-staged-note",
        kind: "agent_note",
        recordedAt: "2026-06-08T20:18:00.000Z",
        summary: "context-loss Sentinel staged note stays visible",
        producedRefs: [{
          kind: "arc",
          locator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-staged.json",
        }],
        meta: {
          source: "context-loss-sentinel",
          receiptId: "sentinel-staged",
        },
      })}\n`,
      "utf-8",
    )
    execFileSync("git", ["add", "arc/flight-recorder/events/2026-06-08.jsonl"], { cwd: agentRoot, stdio: "pipe" })

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:19:00.000Z"),
      createReceiptId: () => "sentinel-staged-event-visible",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: ["M  arc/flight-recorder/events/2026-06-08.jsonl"],
      },
    })
  })

  it("keeps ordinary flight-recorder dirt visible during daemon-health bundle checks", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:20:00.000Z"),
      createReceiptId: () => "sentinel-ordinary-recorder-ready-anchor",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    trackEmptyFlightRecorderDay(agentRoot)
    commitBundleBaseline(agentRoot)
    recordFlightRecorderEvent(agentRoot, {
      id: "fr-human-recorder-note",
      kind: "agent_note",
      recordedAt: "2026-06-08T20:21:00.000Z",
      summary: "ordinary flight-recorder note",
      producedRefs: [{
        kind: "arc",
        locator: "arc/notes/human-note.json",
      }],
      meta: {
        source: "human",
      },
    })

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:22:00.000Z"),
      createReceiptId: () => "sentinel-ordinary-recorder-dirty",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: expect.arrayContaining([
          " M arc/flight-recorder/events/2026-06-08.jsonl",
          " M arc/flight-recorder/latest.json",
        ]),
      },
    })
  })

  it("keeps flight-recorder dirt visible when Sentinel ownership cannot be proven", async () => {
    const agentRoot = makeAgentRoot()
    writeFlightRecorderResume(agentRoot, {
      ...readyResume(),
      lastSafeCheckpoint: {
        turnId: null,
        sessionRef: "codex/session",
        recordedAt: "2026-06-08T20:30:00.000Z",
        sourceEventIds: ["fr-sentinel-uncommitted-recovered"],
      },
    })
    const eventsDir = path.join(agentRoot, "arc", "flight-recorder", "events")
    fs.mkdirSync(eventsDir, { recursive: true })
    fs.writeFileSync(
      path.join(eventsDir, "2026-06-08.jsonl"),
      `${JSON.stringify({
        schemaVersion: 1,
        id: "fr-sentinel-uncommitted-recovered",
        kind: "agent_note",
        recordedAt: "2026-06-08T20:30:00.000Z",
        summary: "context-loss Sentinel cleared its prior recovery blocker",
        producedRefs: [{
          kind: "arc",
          locator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-uncommitted.json",
        }],
        meta: {
          source: "context-loss-sentinel",
          receiptId: "sentinel-uncommitted",
        },
      })}\n`,
      "utf-8",
    )
    fs.writeFileSync(path.join(eventsDir, "bad.jsonl"), "not-json\n", "utf-8")
    fs.writeFileSync(
      path.join(eventsDir, "bad-ref.jsonl"),
      `${JSON.stringify({
        schemaVersion: 1,
        id: "fr-sentinel-bad-produced-ref",
        kind: "agent_note",
        recordedAt: "2026-06-08T20:30:30.000Z",
        summary: "context-loss Sentinel event with unprovable produced ref",
        producedRefs: [{}],
        meta: {
          source: "context-loss-sentinel",
          receiptId: "sentinel-bad-produced-ref",
        },
      })}\n`,
      "utf-8",
    )
    fs.writeFileSync(
      path.join(eventsDir, "bad-null-ref.jsonl"),
      `${JSON.stringify({
        schemaVersion: 1,
        id: "fr-sentinel-bad-null-produced-ref",
        kind: "agent_note",
        recordedAt: "2026-06-08T20:30:45.000Z",
        summary: "context-loss Sentinel event with null produced ref",
        producedRefs: [null],
        meta: {
          source: "context-loss-sentinel",
          receiptId: "sentinel-bad-null-produced-ref",
        },
      })}\n`,
      "utf-8",
    )
    fs.writeFileSync(
      path.join(eventsDir, "bad-string-ref.jsonl"),
      `${JSON.stringify({
        schemaVersion: 1,
        id: "fr-sentinel-bad-string-produced-ref",
        kind: "agent_note",
        recordedAt: "2026-06-08T20:30:50.000Z",
        summary: "context-loss Sentinel event with string produced ref",
        producedRefs: "not-array",
        meta: {
          source: "context-loss-sentinel",
          receiptId: "sentinel-bad-string-produced-ref",
        },
      })}\n`,
      "utf-8",
    )

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:31:00.000Z"),
      createReceiptId: () => "sentinel-unproven-recorder-dirt",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: [
          " M arc/flight-recorder/latest.json",
          " D arc/flight-recorder/events/deleted.jsonl",
          " M arc/flight-recorder/events/2026-06-08.jsonl",
          "?? arc/flight-recorder/events/bad.jsonl",
          "?? arc/flight-recorder/events/bad-ref.jsonl",
          "?? arc/flight-recorder/events/bad-null-ref.jsonl",
          "?? arc/flight-recorder/events/bad-string-ref.jsonl",
          "?? arc/flight-recorder/events/missing.jsonl",
        ].join("\n"),
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: [
          " M arc/flight-recorder/latest.json",
          " D arc/flight-recorder/events/deleted.jsonl",
          " M arc/flight-recorder/events/2026-06-08.jsonl",
          "?? arc/flight-recorder/events/bad.jsonl",
          "?? arc/flight-recorder/events/bad-ref.jsonl",
          "?? arc/flight-recorder/events/bad-null-ref.jsonl",
          "?? arc/flight-recorder/events/bad-string-ref.jsonl",
          "?? arc/flight-recorder/events/missing.jsonl",
        ],
      },
    })
  })

  it("keeps deleted, untracked, and staged flight-recorder latest dirt visible during daemon-health checks", async () => {
    const agentRoot = makeAgentRoot()

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:32:00.000Z"),
      createReceiptId: () => "sentinel-latest-delete-untracked-visible",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: [
          " D arc/flight-recorder/latest.json",
          "?? arc/flight-recorder/latest.json",
          "M  arc/flight-recorder/latest.json",
        ].join("\n"),
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: [
          " D arc/flight-recorder/latest.json",
          "?? arc/flight-recorder/latest.json",
          "M  arc/flight-recorder/latest.json",
        ],
      },
    })
  })

  it("keeps flight-recorder latest dirt visible when checkpoint events are missing", async () => {
    const agentRoot = makeAgentRoot()
    commitBundleBaseline(agentRoot)
    writeFlightRecorderResume(agentRoot, {
      ...readyResume(),
      lastSafeCheckpoint: {
        turnId: null,
        sessionRef: "codex/session",
        recordedAt: "2026-06-08T20:33:00.000Z",
        sourceEventIds: ["fr-sentinel-fake"],
      },
    })

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:34:00.000Z"),
      createReceiptId: () => "sentinel-latest-missing-event-visible",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: " M arc/flight-recorder/latest.json",
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: [" M arc/flight-recorder/latest.json"],
      },
    })
  })

  it("keeps flight-recorder latest dirt visible when HEAD cannot prove the baseline", async () => {
    const agentRoot = makeAgentRoot()
    appendSentinelFlightRecorderEvent(agentRoot, {
      id: "fr-sentinel-no-head-baseline",
      recordedAt: "2026-06-08T20:34:10.000Z",
      receiptId: "sentinel-no-head-baseline",
    })
    writeFlightRecorderResume(agentRoot, {
      ...readyResume(),
      lastSafeCheckpoint: {
        turnId: null,
        sessionRef: "codex/session",
        recordedAt: "2026-06-08T20:34:10.000Z",
        sourceEventIds: ["fr-sentinel-no-head-baseline"],
      },
    })

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:34:20.000Z"),
      createReceiptId: () => "sentinel-latest-no-head-visible",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: " M arc/flight-recorder/latest.json",
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: [" M arc/flight-recorder/latest.json"],
      },
    })
  })

  it("keeps blocked flight-recorder latest dirt visible when it points at a recovery event", async () => {
    const agentRoot = makeAgentRoot()
    commitBundleBaseline(agentRoot)
    appendSentinelFlightRecorderEvent(agentRoot, {
      id: "fr-sentinel-recovery-cannot-prove-blocked",
      recordedAt: "2026-06-08T20:34:30.000Z",
      receiptId: "sentinel-recovery-cannot-prove-blocked",
    })
    writeFlightRecorderResume(agentRoot, {
      ...readyResume({
        canContinue: false,
        blockedBecause: ["context-loss Sentinel blocked: provider:outward: unavailable"],
      }),
      lastSafeCheckpoint: {
        turnId: null,
        sessionRef: "codex/session",
        recordedAt: "2026-06-08T20:34:30.000Z",
        sourceEventIds: ["fr-sentinel-recovery-cannot-prove-blocked"],
      },
    })

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:34:40.000Z"),
      createReceiptId: () => "sentinel-latest-blocked-wrong-event-visible",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: " M arc/flight-recorder/latest.json",
      }),
    })

    expect(receipt.verdict).toBe("blocked")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: [" M arc/flight-recorder/latest.json"],
      },
    })
  })

  it("keeps cleared flight-recorder latest dirt visible when it points at a blocker event", async () => {
    const agentRoot = makeAgentRoot()
    commitBundleBaseline(agentRoot)
    appendSentinelBlockerEvent(agentRoot, {
      id: "fr-sentinel-blocker-cannot-prove-cleared",
      recordedAt: "2026-06-08T20:34:50.000Z",
      receiptId: "sentinel-blocker-cannot-prove-cleared",
    })
    writeFlightRecorderResume(agentRoot, {
      ...readyResume(),
      lastSafeCheckpoint: {
        turnId: null,
        sessionRef: "codex/session",
        recordedAt: "2026-06-08T20:34:50.000Z",
        sourceEventIds: ["fr-sentinel-blocker-cannot-prove-cleared"],
      },
    })

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:34:55.000Z"),
      createReceiptId: () => "sentinel-latest-cleared-wrong-event-visible",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: " M arc/flight-recorder/latest.json",
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: [" M arc/flight-recorder/latest.json"],
      },
    })
  })

  it("keeps flight-recorder latest dirt visible when HEAD is not a valid resume", async () => {
    const agentRoot = makeAgentRoot()
    fs.writeFileSync(path.join(agentRoot, "arc", "flight-recorder", "latest.json"), "{not-json\n", "utf-8")
    commitBundleBaseline(agentRoot)
    appendSentinelFlightRecorderEvent(agentRoot, {
      id: "fr-sentinel-bad-head-recovered",
      recordedAt: "2026-06-08T20:35:00.000Z",
      receiptId: "sentinel-bad-head-recovered",
    })
    writeFlightRecorderResume(agentRoot, {
      ...readyResume(),
      lastSafeCheckpoint: {
        turnId: null,
        sessionRef: "codex/session",
        recordedAt: "2026-06-08T20:35:00.000Z",
        sourceEventIds: ["fr-sentinel-bad-head-recovered"],
      },
    })

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:36:00.000Z"),
      createReceiptId: () => "sentinel-latest-bad-head-visible",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: " M arc/flight-recorder/latest.json",
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: [" M arc/flight-recorder/latest.json"],
      },
    })
  })

  it("keeps flight-recorder latest dirt visible when Sentinel changed non-checkpoint resume state", async () => {
    const agentRoot = makeAgentRoot()
    commitBundleBaseline(agentRoot)
    appendSentinelFlightRecorderEvent(agentRoot, {
      id: "fr-sentinel-material-change",
      recordedAt: "2026-06-08T20:37:00.000Z",
      receiptId: "sentinel-material-change",
    })
    writeFlightRecorderResume(agentRoot, {
      ...readyResume({
        currentAsk: {
          value: "new current ask should stay visible",
          confidence: "current",
          sourceEventIds: ["fr-new-ask"],
        },
      }),
      lastSafeCheckpoint: {
        turnId: null,
        sessionRef: "codex/session",
        recordedAt: "2026-06-08T20:37:00.000Z",
        sourceEventIds: ["fr-sentinel-material-change"],
      },
    })

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:38:00.000Z"),
      createReceiptId: () => "sentinel-latest-material-visible",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({
        ok: true,
        porcelain: " M arc/flight-recorder/latest.json",
      }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
      meta: {
        dirtyEntries: [" M arc/flight-recorder/latest.json"],
      },
    })
  })

  it("uses coalesced daemon-health order watermarks for older delayed refreshes", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-health-first",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-health-coalesced",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    const watermarkAfterNewer = JSON.parse(fs.readFileSync(sentinelWatermarkPath(agentRoot), "utf-8"))
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-older-coalesced",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    expect(JSON.parse(fs.readFileSync(sentinelWatermarkPath(agentRoot), "utf-8"))).toEqual(watermarkAfterNewer)
    const delayed = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:11:30.000Z"),
      createReceiptId: () => "sentinel-delayed-blocked",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:11:00.000Z", error: "provider had recovered by the later health check" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(delayed.id).toBe("sentinel-delayed-blocked")
    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latest?.id).toBe("sentinel-health-first")
    expect(view.latestReady?.id).toBe("sentinel-health-first")
    expect(view.history.map((entry) => entry.id)).toEqual([
      "sentinel-health-first",
      "sentinel-delayed-blocked",
    ])
  })

  it("does not treat tracked file mtimes as Sentinel ordering authority", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-ready-before-touch",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    const touched = new Date("2026-06-08T21:00:00.000Z")
    fs.utimesSync(paths.latest, touched, touched)
    fs.utimesSync(paths.latestReady, touched, touched)

    const laterReady = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-ready-after-touch",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(laterReady.id).toBe("sentinel-ready-after-touch")
    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latest?.id).toBe("sentinel-ready-after-touch")
    expect(view.latestReady?.id).toBe("sentinel-ready-after-touch")
  })

  it("treats corrupt local coalescence watermarks as disposable cache", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-health-first",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    const watermarkPath = sentinelWatermarkPath(agentRoot)
    fs.writeFileSync(watermarkPath, "{not-json", "utf-8")
    const beforeMalformedJson = sentinelFileSnapshot(paths.rootDir)
    const beforeMalformedJsonMetadata = sentinelFileMetadataSnapshot(paths.rootDir)

    const afterMalformedJson = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-after-malformed-watermark",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    expect(afterMalformedJson.id).toBe("sentinel-health-first")
    expect(sentinelFileSnapshot(paths.rootDir)).toEqual(beforeMalformedJson)
    expect(sentinelFileMetadataSnapshot(paths.rootDir)).toEqual(beforeMalformedJsonMetadata)
    expect(fs.existsSync(path.join(paths.receiptsDir, "sentinel-health-after-malformed-watermark.json"))).toBe(false)
    expect(JSON.parse(fs.readFileSync(watermarkPath, "utf-8"))).toMatchObject({
      latest: {
        generatedAt: "2026-06-08T20:11:00.000Z",
        id: "sentinel-health-after-malformed-watermark",
      },
      latestReady: {
        generatedAt: "2026-06-08T20:11:00.000Z",
        id: "sentinel-health-after-malformed-watermark",
      },
    })

    fs.writeFileSync(
      watermarkPath,
      `${JSON.stringify({
        schemaVersion: 1,
        latest: { generatedAt: "not-a-date", id: "sentinel-fake-latest" },
        latestReady: { generatedAt: "2026-06-08T20:12:00.000Z" },
      })}\n`,
      "utf-8",
    )

    const before = sentinelFileSnapshot(paths.rootDir)
    const beforeMetadata = sentinelFileMetadataSnapshot(paths.rootDir)
    const afterInvalidOrders = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-health-after-invalid-watermark",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(afterInvalidOrders.id).toBe("sentinel-health-first")
    expect(sentinelFileSnapshot(paths.rootDir)).toEqual(before)
    expect(sentinelFileMetadataSnapshot(paths.rootDir)).toEqual(beforeMetadata)
    expect(JSON.parse(fs.readFileSync(watermarkPath, "utf-8"))).toMatchObject({
      latest: {
        generatedAt: "2026-06-08T20:12:00.000Z",
        id: "sentinel-health-after-invalid-watermark",
      },
      latestReady: {
        generatedAt: "2026-06-08T20:12:00.000Z",
        id: "sentinel-health-after-invalid-watermark",
      },
    })
  })

  it("writes a fresh latest-ready when a ready daemon-health receipt changes latest", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-health-ready-old",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-blocked",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:11:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    const readyNew = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-health-ready-new",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(readyNew.id).toBe("sentinel-health-ready-new")
    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latest?.id).toBe("sentinel-health-ready-new")
    expect(view.latestReady?.id).toBe("sentinel-health-ready-new")
  })

  it("uses the latest-ready order watermark to reject delayed older ready receipts", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-health-ready-old",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-health-ready-coalesced",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:13:00.000Z"),
      createReceiptId: () => "sentinel-health-blocked",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:13:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    const delayedReady = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-delayed-ready",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(delayedReady.id).toBe("sentinel-delayed-ready")
    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latest?.id).toBe("sentinel-health-blocked")
    expect(view.latestReady?.id).toBe("sentinel-health-ready-old")
    expect(JSON.parse(fs.readFileSync(contextLossSentinelPaths(agentRoot).latestReady, "utf-8")).id)
      .toBe("sentinel-health-ready-old")
  })

  it("uses coalesced receipt ids to fence same-timestamp stale candidates", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-health-ready-old",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-z-coalesced",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    const watermarkAfterHigherId = JSON.parse(fs.readFileSync(sentinelWatermarkPath(agentRoot), "utf-8"))
    const beforeLowerIdHealth = sentinelFileSnapshot(paths.rootDir)
    const beforeLowerIdHealthMetadata = sentinelFileMetadataSnapshot(paths.rootDir)

    const lowerIdHealthSameTimestamp = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-a-coalesced",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(lowerIdHealthSameTimestamp.id).toBe("sentinel-health-ready-old")
    expect(sentinelFileSnapshot(paths.rootDir)).toEqual(beforeLowerIdHealth)
    expect(sentinelFileMetadataSnapshot(paths.rootDir)).toEqual(beforeLowerIdHealthMetadata)
    expect(JSON.parse(fs.readFileSync(sentinelWatermarkPath(agentRoot), "utf-8"))).toEqual(watermarkAfterHigherId)
    expect(fs.existsSync(path.join(paths.receiptsDir, "sentinel-a-coalesced.json"))).toBe(false)

    const lowerIdSameTimestamp = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-a-stale",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:12:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(lowerIdSameTimestamp.id).toBe("sentinel-a-stale")
    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latest?.id).toBe("sentinel-health-ready-old")
    expect(view.latestReady?.id).toBe("sentinel-health-ready-old")
  })

  it("does not coalesce non-ready daemon-health refreshes when latest-ready state must be cleared", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-health-ready",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-blocked",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:11:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    fs.rmSync(paths.latestReady)

    const cleared = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-health-cleared",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:12:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(cleared.id).toBe("sentinel-health-cleared")
    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latest?.id).toBe("sentinel-health-cleared")
    expect(view.latest?.latestReadyLocator).toBeNull()
    expect(view.latestReady).toBeNull()
  })

  it("coalesces unchanged watch daemon-health refreshes without touching latest-ready", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-health-watch-first",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "stale", checkedAt: "2026-06-08T20:10:00.000Z", reason: "scheduled live check skipped" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    const before = sentinelFileSnapshot(paths.rootDir)
    const beforeMetadata = sentinelFileMetadataSnapshot(paths.rootDir)

    const coalesced = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-watch-second",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "stale", checkedAt: "2026-06-08T20:10:00.000Z", reason: "scheduled live check skipped" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(coalesced.id).toBe("sentinel-health-watch-first")
    expect(sentinelFileSnapshot(paths.rootDir)).toEqual(before)
    expect(sentinelFileMetadataSnapshot(paths.rootDir)).toEqual(beforeMetadata)
    expect(JSON.parse(fs.readFileSync(sentinelWatermarkPath(agentRoot), "utf-8"))).toMatchObject({
      latest: {
        generatedAt: "2026-06-08T20:11:00.000Z",
        id: "sentinel-health-watch-second",
      },
      latestReady: null,
    })
    expect(fs.existsSync(paths.latestReady)).toBe(false)
    expect(fs.existsSync(path.join(paths.receiptsDir, "sentinel-health-watch-second.json"))).toBe(false)
  })

  it("does not coalesce ready daemon-health refreshes when latest-ready must be restored", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-health-first",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    fs.rmSync(paths.latestReady)

    const restored = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-health-restored",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(restored.id).toBe("sentinel-health-restored")
    expect(JSON.parse(fs.readFileSync(paths.latestReady, "utf-8")).id).toBe("sentinel-health-restored")
    expect(fs.existsSync(path.join(paths.receiptsDir, "sentinel-health-restored.json"))).toBe(true)
    expect(readContextLossSentinelView(agentRoot, { limit: 5 }).history.map((entry) => entry.id)).toEqual([
      "sentinel-health-first",
      "sentinel-health-restored",
    ])
  })

  it("does not restore missing latest-ready from an older ready receipt", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-health-ready-latest",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    fs.rmSync(paths.latestReady)
    fs.rmSync(sentinelWatermarkPath(agentRoot), { force: true })

    const delayedReady = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-delayed-ready-restore",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(delayedReady.id).toBe("sentinel-delayed-ready-restore")
    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latest?.id).toBe("sentinel-health-ready-latest")
    expect(view.latestReady).toBeNull()
    expect(fs.existsSync(paths.latestReady)).toBe(false)
    expect(view.history.map((entry) => entry.id)).toEqual([
      "sentinel-health-ready-latest",
      "sentinel-delayed-ready-restore",
    ])
  })

  it("does not restore missing latest from an older receipt when the watermark is newer", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-health-ready-tracked",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-health-ready-watermark",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    fs.rmSync(paths.latest)

    const delayedBlocked = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-delayed-blocked-latest-restore",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:11:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(delayedBlocked.id).toBe("sentinel-delayed-blocked-latest-restore")
    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latest).toBeNull()
    expect(view.latestReady?.id).toBe("sentinel-health-ready-tracked")
    expect(fs.existsSync(paths.latest)).toBe(false)
  })

  it("does not restore missing latest from an older receipt when latest-ready is newer", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:12:00.000Z"),
      createReceiptId: () => "sentinel-health-ready-only",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    fs.rmSync(paths.latest)
    fs.rmSync(sentinelWatermarkPath(agentRoot), { force: true })

    const delayedBlocked = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-delayed-blocked-latest-ready-fence",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:11:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(delayedBlocked.id).toBe("sentinel-delayed-blocked-latest-ready-fence")
    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latest).toBeNull()
    expect(view.latestReady?.id).toBe("sentinel-health-ready-only")
    expect(fs.existsSync(paths.latest)).toBe(false)
  })

  it("uses the wall clock when a refresh does not inject time", async () => {
    vi.useFakeTimers()
    vi.setSystemTime(new Date("2026-06-08T20:10:30.000Z"))
    const agentRoot = makeAgentRoot()

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "manual_cli",
      createReceiptId: () => "sentinel-default-clock",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(receipt.generatedAt).toBe("2026-06-08T20:10:30.000Z")
  })

  it("preserves latest-ready when a later blocked receipt becomes latest", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:10:00.000Z"),
      createReceiptId: () => "sentinel-ready",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    const blocked = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "provider_failover",
      now: () => new Date("2026-06-08T20:11:00.000Z"),
      createReceiptId: () => "sentinel-blocked",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:11:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(blocked.verdict).toBe("blocked")
    expect(blocked.latestReadyLocator).toBe("arc/flight-recorder/context-loss-sentinel/latest-ready.json")
    expect(formatContextLossSentinelText(blocked)).toContain("repair: ouro check --agent slugger --lane outward")
    expect(signal(blocked.signals, "provider:outward")).toMatchObject({
      kind: "provider_lane",
      status: "fail",
      severity: "critical",
      verdictImpact: "blocked",
      repair: {
        actor: "agent-runnable",
        kind: "provider-live-check",
        command: "ouro check --agent slugger --lane outward",
      },
    })

    const view = readContextLossSentinelView(agentRoot, { limit: 10 })
    expect(view.latest?.id).toBe("sentinel-blocked")
    expect(view.latestReady?.id).toBe("sentinel-ready")
    expect(view.history.map((entry) => entry.id)).toEqual(["sentinel-ready", "sentinel-blocked"])
  })

  it("persists canonical POSIX logical locators independent of platform path separators", async () => {
    const actualPath = await vi.importActual<typeof import("path")>("path")
    vi.resetModules()
    vi.doMock("path", () => ({
      ...actualPath,
      join: (...parts: string[]) => parts[0] === "arc" ? parts.join("\\") : actualPath.join(...parts),
    }))

    try {
      const isolated = await import("../../heart/context-loss-sentinel")
      const agentRoot = makeAgentRoot("sentinel-posix-locators-")

      const receipt = await isolated.refreshContextLossSentinel("slugger", agentRoot, {
        trigger: "post_turn",
        now: () => new Date("2026-06-08T20:12:00.000Z"),
        createReceiptId: () => "sentinel-posix-locators",
        providerVisibility: providerVisibility(),
        daemonHealthResults: okHealth(),
        gitStatus: () => ({ ok: true, porcelain: "" }),
      })

      expect(receipt.receiptLocator)
        .toBe("arc/flight-recorder/context-loss-sentinel/receipts/sentinel-posix-locators.json")
      expect(receipt.latestReadyLocator).toBe("arc/flight-recorder/context-loss-sentinel/latest-ready.json")
      expect(receipt.sourceLocators).toContain("arc/flight-recorder/context-loss-sentinel/history/2026-06-08.jsonl")
      expect(receipt.sourceLocators.join("\n")).not.toContain("\\")
    } finally {
      vi.doUnmock("path")
      vi.resetModules()
    }
  })

  it("drills durable latest-ready recovery across fresh-process context wipe provider receipts", async () => {
    const agentRoot = makeAgentRoot("context-wipe-drill-")
    const helperPath = path.join(process.cwd(), "src", "__tests__", "heart", "context-loss-sentinel-child-process.test.ts")
    const ready = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-09T21:00:00.000Z"),
      createReceiptId: () => "sentinel-context-wipe-ready",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    const cases: Array<{
      scenario: string
      receiptId: string
      generatedAt: string
      trigger: "session_start" | "daemon_health" | "provider_failover"
      verdict: "blocked" | "watch"
      signalId: string
      signal: Partial<ContextLossSentinelSignal>
      repair: Partial<NonNullable<ContextLossSentinelSignal["repair"]>>
      summary: string
    }> = [
      {
        scenario: "outward_failed",
        receiptId: "sentinel-context-wipe-outward-failed",
        generatedAt: "2026-06-09T21:01:00.000Z",
        trigger: "session_start",
        verdict: "blocked",
        signalId: "provider:outward",
        signal: { status: "fail", severity: "critical", verdictImpact: "blocked" },
        repair: { actor: "agent-runnable", kind: "provider-live-check", command: "ouro check --agent slugger --lane outward" },
        summary: "outward live check failed",
      },
      {
        scenario: "inner_missing",
        receiptId: "sentinel-context-wipe-inner-missing",
        generatedAt: "2026-06-09T21:02:00.000Z",
        trigger: "provider_failover",
        verdict: "blocked",
        signalId: "provider:inner",
        signal: { status: "fail", severity: "critical", verdictImpact: "blocked" },
        repair: { actor: "human-required", kind: "provider-credential", command: "ouro auth --agent slugger --provider anthropic" },
        summary: "inner credentials missing",
      },
      {
        scenario: "unknown_readiness",
        receiptId: "sentinel-context-wipe-unknown-readiness",
        generatedAt: "2026-06-09T21:03:00.000Z",
        trigger: "daemon_health",
        verdict: "watch",
        signalId: "provider:outward",
        signal: { status: "warn", severity: "warn", verdictImpact: "watch" },
        repair: { actor: "agent-runnable", kind: "provider-live-check", command: "ouro check --agent slugger --lane outward" },
        summary: "outward readiness unknown",
      },
      {
        scenario: "stale_with_evidence",
        receiptId: "sentinel-context-wipe-stale-evidence",
        generatedAt: "2026-06-09T21:04:00.000Z",
        trigger: "daemon_health",
        verdict: "watch",
        signalId: "provider:outward",
        signal: { status: "warn", severity: "warn", verdictImpact: "watch" },
        repair: { actor: "agent-runnable", kind: "provider-live-check", command: "ouro check --agent slugger --lane outward" },
        summary: "outward readiness stale",
      },
      {
        scenario: "stale_without_evidence",
        receiptId: "sentinel-context-wipe-stale-without-evidence",
        generatedAt: "2026-06-09T21:05:00.000Z",
        trigger: "daemon_health",
        verdict: "watch",
        signalId: "provider:outward",
        signal: { status: "warn", severity: "warn", verdictImpact: "watch" },
        repair: { actor: "agent-runnable", kind: "provider-live-check", command: "ouro check --agent slugger --lane outward" },
        summary: "outward readiness unknown",
      },
    ]

    for (const testCase of cases) {
      await runChildVitest(helperPath, {
        SENTINEL_AGENT_ROOT: agentRoot,
        SENTINEL_RECEIPT_ID: testCase.receiptId,
        SENTINEL_GENERATED_AT: testCase.generatedAt,
        SENTINEL_TRIGGER: testCase.trigger,
        SENTINEL_PROVIDER_SCENARIO: testCase.scenario,
      })

      const view = readContextLossSentinelView(agentRoot, { limit: 20 })
      const receipt = view.history.find((entry) => entry.id === testCase.receiptId)
      expect(receipt, `expected ${testCase.receiptId}`).toBeTruthy()
      expect(view.latest?.id).toBe(testCase.receiptId)
      expect(view.latestReady?.id).toBe(ready.id)
      expect(receipt!.verdict).toBe(testCase.verdict)
      expect(receipt!.latestReadyLocator).toBe("arc/flight-recorder/context-loss-sentinel/latest-ready.json")
      expect(receipt!.recoveryAnchor).toMatchObject({
        kind: "latest-ready",
        currentAsk: ready.recoveryAnchor.currentAsk,
        nextSafeAction: ready.recoveryAnchor.nextSafeAction,
        flightRecorderLatestLocator: "arc/flight-recorder/latest.json",
      })
      const providerSignal = signal(receipt!.signals, testCase.signalId)
      expect(providerSignal).toMatchObject({
        kind: "provider_lane",
        source: { kind: "provider-visibility", locator: `agent.json#providers.${testCase.signalId.split(":")[1]}` },
        ...testCase.signal,
        repair: testCase.repair,
      })
      expect(providerSignal.summary).toContain(testCase.summary)
    }
  }, 30_000)

  it("does not hide a broken current Arc behind latest-ready when provider risk is also present", async () => {
    const agentRoot = makeAgentRoot("context-wipe-broken-arc-")
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-09T21:10:00.000Z"),
      createReceiptId: () => "sentinel-broken-arc-ready-anchor",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    writeFlightRecorderResume(agentRoot, {
      ...readyResume(),
      hasCompleteState: false,
      canContinue: false,
      missing: ["currentAsk"],
      currentAsk: { value: null, confidence: "unknown", sourceEventIds: [] },
      nextSafeAction: { value: null, stopBefore: [], sourceEventIds: [] },
      blockedBecause: ["human-authored current Arc state is incomplete"],
      lastSafeCheckpoint: {
        ...readyResume().lastSafeCheckpoint,
        sourceEventIds: ["fr-human-broken-current-arc"],
      },
    })

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-09T21:11:00.000Z"),
      createReceiptId: () => "sentinel-broken-arc-plus-provider-risk",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "unknown", reason: "fresh process has no provider readiness cache" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(receipt.verdict).toBe("blocked")
    expect(signal(receipt.signals, "gauntlet:context-loss")).toMatchObject({
      status: "fail",
      verdictImpact: "blocked",
    })
    expect(signal(receipt.signals, "provider:outward")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
    })
    expect(receipt.latestReadyLocator).toBe("arc/flight-recorder/context-loss-sentinel/latest-ready.json")
    expect(receipt.recoveryAnchor.kind).toBe("flight-recorder")
    expect(receipt.resumeSnapshot.currentAsk.value).toBeNull()
  })

  it("classifies every provider state for both outward and inner lanes with repair actors, sources, severity, and verdict impact", () => {
    const lanes = ["outward", "inner"] as const
    const cases: Array<{
      label: string
      makeLane: (lane: "outward" | "inner") => ProviderVisibilityLane
      expected: (lane: "outward" | "inner") => Partial<ContextLossSentinelSignal>
      expectedRepair?: (lane: "outward" | "inner") => Partial<NonNullable<ContextLossSentinelSignal["repair"]>>
      expectedSummary: (lane: "outward" | "inner") => string
    }> = [
      {
        label: "configured and ready",
        makeLane: (lane) => configuredLane(lane),
        expected: (lane) => ({ id: `provider:${lane}`, status: "pass", severity: "info", verdictImpact: "none" }),
        expectedSummary: (lane) => `${lane} provider ready`,
      },
      {
        label: "unconfigured",
        makeLane: (lane) => unconfiguredLane(lane),
        expected: (lane) => ({ id: `provider:${lane}`, status: "fail", severity: "critical", verdictImpact: "blocked" }),
        expectedRepair: (lane) => ({
          actor: "human-choice",
          kind: "provider-selection",
          command: `ouro use --agent slugger --lane ${lane} --provider <provider> --model <model>`,
        }),
        expectedSummary: (lane) => `${lane} provider unconfigured`,
      },
      {
        label: "missing credentials",
        makeLane: (lane) => configuredLane(lane, {
          credential: {
            status: "missing",
            repairCommand: `ouro auth --agent slugger --provider ${lane === "outward" ? "minimax" : "anthropic"}`,
          },
        }),
        expected: (lane) => ({ id: `provider:${lane}`, status: "fail", severity: "critical", verdictImpact: "blocked" }),
        expectedRepair: (lane) => ({
          actor: "human-required",
          kind: "provider-credential",
          command: `ouro auth --agent slugger --provider ${lane === "outward" ? "minimax" : "anthropic"}`,
        }),
        expectedSummary: (lane) => `${lane} credentials missing`,
      },
      {
        label: "vault unavailable",
        makeLane: (lane) => configuredLane(lane, {
          credential: {
            status: "invalid-pool",
            repairCommand: "ouro vault unlock --agent slugger",
          },
        }),
        expected: (lane) => ({ id: `provider:${lane}`, status: "fail", severity: "critical", verdictImpact: "blocked" }),
        expectedRepair: () => ({
          actor: "human-required",
          kind: "vault-unavailable",
          command: "ouro vault unlock --agent slugger",
        }),
        expectedSummary: (lane) => `${lane} credential vault unavailable`,
      },
      {
        label: "credential cache not loaded",
        makeLane: (lane) => configuredLane(lane, {
          credential: {
            status: "not-loaded",
            repairCommand: "ouro provider refresh --agent slugger",
          },
        }),
        expected: (lane) => ({ id: `provider:${lane}`, status: "warn", severity: "warn", verdictImpact: "watch" }),
        expectedRepair: () => ({
          actor: "agent-runnable",
          kind: "provider-credential-cache",
          command: "ouro provider refresh --agent slugger",
        }),
        expectedSummary: (lane) => `${lane} credentials not loaded`,
      },
      {
        label: "unknown readiness",
        makeLane: (lane) => configuredLane(lane, {
          readiness: { status: "unknown", reason: "no live check has run after daemon start" },
        }),
        expected: (lane) => ({ id: `provider:${lane}`, status: "warn", severity: "warn", verdictImpact: "watch" }),
        expectedRepair: (lane) => ({
          actor: "agent-runnable",
          kind: "provider-live-check",
          command: `ouro check --agent slugger --lane ${lane}`,
        }),
        expectedSummary: (lane) => `${lane} readiness unknown`,
      },
      {
        label: "failed live check",
        makeLane: (lane) => configuredLane(lane, {
          readiness: {
            status: "failed",
            checkedAt: "2026-06-08T20:12:00.000Z",
            error: "provider returned 503",
            attempts: 2,
          },
        }),
        expected: (lane) => ({ id: `provider:${lane}`, status: "fail", severity: "critical", verdictImpact: "blocked" }),
        expectedRepair: (lane) => ({
          actor: "agent-runnable",
          kind: "provider-live-check",
          command: `ouro check --agent slugger --lane ${lane}`,
        }),
        expectedSummary: (lane) => `${lane} live check failed`,
      },
      {
        label: "stale readiness with persisted source",
        makeLane: (lane) => configuredLane(lane, {
          readiness: {
            status: "stale",
            checkedAt: "2026-06-08T17:00:00.000Z",
            reason: "persisted readiness older than policy",
          },
        }),
        expected: (lane) => ({ id: `provider:${lane}`, status: "warn", severity: "warn", verdictImpact: "watch" }),
        expectedRepair: (lane) => ({
          actor: "agent-runnable",
          kind: "provider-live-check",
          command: `ouro check --agent slugger --lane ${lane}`,
        }),
        expectedSummary: (lane) => `${lane} readiness stale`,
      },
      {
        label: "stale readiness without evidence degrades to unknown",
        makeLane: (lane) => configuredLane(lane, {
          readiness: { status: "stale" },
        }),
        expected: (lane) => ({ id: `provider:${lane}`, status: "warn", severity: "warn", verdictImpact: "watch" }),
        expectedRepair: (lane) => ({
          actor: "agent-runnable",
          kind: "provider-live-check",
          command: `ouro check --agent slugger --lane ${lane}`,
        }),
        expectedSummary: (lane) => `${lane} readiness unknown`,
      },
    ]

    for (const testCase of cases) {
      for (const lane of lanes) {
        const otherLane = lane === "outward" ? "inner" : "outward"
        const signals = deriveContextLossSentinelProviderSignals(providerVisibility([
          testCase.makeLane(lane),
          configuredLane(otherLane),
        ]))
        const providerSignal = signal(signals, `provider:${lane}`)
        expect(providerSignal, `${testCase.label} ${lane}`).toMatchObject({
          kind: "provider_lane",
          source: {
            kind: "provider-visibility",
            locator: `agent.json#providers.${lane}`,
          },
          ...testCase.expected(lane),
        })
        expect(providerSignal.summary).toContain(testCase.expectedSummary(lane))
        if (testCase.expectedRepair) {
          expect(providerSignal.repair).toMatchObject(testCase.expectedRepair(lane))
        }
      }
    }

    const backup = { provider: "minimax", model: "MiniMax-M3" } as const
    for (const error of ["out of credit", undefined]) {
      const [onBackup] = deriveContextLossSentinelProviderSignals(providerVisibility([configuredLane("outward", { readiness: { status: "failed", ...(error ? { error } : {}), backup } })]))
      // Turns work on the backup, so a failed main provider must not read as blocked.
      expect(onBackup).toMatchObject({ verdictImpact: "watch", summary: expect.stringContaining("answering on its backup, minimax / MiniMax-M3") })
    }

    const partialSignals = deriveContextLossSentinelProviderSignals(providerVisibility([configuredLane("outward")]))
    expect(signal(partialSignals, "provider:inner")).toMatchObject({
      kind: "provider_lane",
      status: "fail",
      severity: "critical",
      verdictImpact: "blocked",
      summary: "inner provider visibility missing from deterministic provider report",
      repair: {
        actor: "agent-runnable",
        kind: "provider-visibility",
        command: "ouro work sentinel refresh --agent slugger",
      },
    })

    const missingSignals = deriveContextLossSentinelProviderSignals(providerVisibility([]))
    expect(signal(missingSignals, "provider:outward").summary).toBe("outward provider visibility missing from deterministic provider report")
    expect(signal(missingSignals, "provider:inner").summary).toBe("inner provider visibility missing from deterministic provider report")
  })

  it("does not invent optional provider readiness metadata", () => {
    const failed = signal(deriveContextLossSentinelProviderSignals(providerVisibility([
      configuredLane("outward", { readiness: { status: "failed" } }),
      configuredLane("inner"),
    ])), "provider:outward")
    expect(failed.summary).toBe("outward live check failed for minimax")
    expect(failed.meta).toMatchObject({
      checkedAt: null,
      attempts: null,
    })

    const stale = signal(deriveContextLossSentinelProviderSignals(providerVisibility([
      configuredLane("outward", { readiness: { status: "stale", checkedAt: "2026-06-08T19:00:00.000Z" } }),
      configuredLane("inner"),
    ])), "provider:outward")
    expect(stale.summary).toBe("outward readiness stale for minimax")
    expect(stale.meta).toMatchObject({
      checkedAt: "2026-06-08T19:00:00.000Z",
    })

    const staleReasonOnly = signal(deriveContextLossSentinelProviderSignals(providerVisibility([
      configuredLane("outward", { readiness: { status: "stale", reason: "persisted readiness expired" } }),
      configuredLane("inner"),
    ])), "provider:outward")
    expect(staleReasonOnly.summary).toBe("outward readiness stale for minimax: persisted readiness expired")
    expect(staleReasonOnly.meta).toMatchObject({
      checkedAt: null,
    })

    const ready = signal(deriveContextLossSentinelProviderSignals(providerVisibility([
      configuredLane("outward", { readiness: { status: "ready" } }),
      configuredLane("inner"),
    ])), "provider:outward")
    expect(ready.summary).toBe("outward provider ready: minimax / minimax-text-01")
    expect(ready.meta).toMatchObject({
      checkedAt: null,
    })
  })

  it("constructs provider visibility during refresh when no injected provider report is supplied", async () => {
    const agentRoot = makeNamedBundleRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_startup",
      now: () => new Date("2026-06-08T20:13:00.000Z"),
      createReceiptId: () => "sentinel-provider-built",
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
      homeDir: agentRoot,
    })

    expect(receipt.signals.map((entry) => entry.id)).toEqual(expect.arrayContaining([
      "provider:outward",
      "provider:inner",
    ]))
    expect(signal(receipt.signals, "provider:outward")).toMatchObject({
      summary: "outward credentials not loaded for minimax",
      kind: "provider_lane",
      repair: {
        actor: "agent-runnable",
        kind: "provider-credential-cache",
        command: "ouro provider refresh --agent slugger",
      },
      source: {
        kind: "provider-visibility",
        locator: "agent.json#providers.outward",
      },
    })
    expect(signal(receipt.signals, "provider:inner")).toMatchObject({
      summary: "inner credentials not loaded for anthropic",
      kind: "provider_lane",
      repair: {
        actor: "agent-runnable",
        kind: "provider-credential-cache",
        command: "ouro provider refresh --agent slugger",
      },
      source: {
        kind: "provider-visibility",
        locator: "agent.json#providers.inner",
      },
    })
  })

  it("turns unhealthy sense and bundle state into deterministic Sentinel signals", async () => {
    const agentRoot = makeAgentRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:15:00.000Z"),
      createReceiptId: () => "sentinel-health-watch",
      providerVisibility: providerVisibility(),
      daemonHealthResults: [
        ...okHealth(),
        {
          name: "agent-processes",
          status: "critical",
          message: "managed agent crashed",
        },
        {
          name: "cron-health",
          status: "warn",
          message: "cron queue delayed",
        },
        {
          name: "sense-probe:bluebubbles",
          status: "critical",
          message: "bluebubbles failed: local attachment disconnected",
        },
      ],
      gitStatus: () => ({
        ok: true,
        porcelain: " M src/heart/context-loss-sentinel.ts\n?? scratch.log\n",
      }),
    })

    expect(receipt.verdict).toBe("blocked")
    expect(signal(receipt.signals, "sense:sense-probe:bluebubbles")).toMatchObject({
      kind: "sense",
      status: "fail",
      severity: "critical",
      verdictImpact: "blocked",
      summary: "bluebubbles failed: local attachment disconnected",
      source: {
        kind: "daemon-health",
        locator: "daemon.health:sense-probe:bluebubbles",
      },
    })
    expect(signal(receipt.signals, "daemon:agent-processes")).toMatchObject({
      kind: "daemon",
      status: "fail",
      severity: "critical",
      verdictImpact: "blocked",
      summary: "managed agent crashed",
      source: {
        kind: "daemon-health",
        locator: "daemon.health:agent-processes",
      },
    })
    expect(signal(receipt.signals, "daemon:cron-health")).toMatchObject({
      kind: "daemon",
      status: "warn",
      severity: "warn",
      verdictImpact: "watch",
      summary: "cron queue delayed",
      source: {
        kind: "daemon-health",
        locator: "daemon.health:cron-health",
      },
    })
    expect(receipt.signals.some((entry) => entry.id === "daemon:disk-space")).toBe(false)
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      kind: "bundle",
      status: "warn",
      severity: "warn",
      verdictImpact: "watch",
      repair: {
        actor: "agent-runnable",
        kind: "bundle-cleanup",
        command: "git status --porcelain=v1 -uall",
      },
    })
  })

  it("degrades when git status is unavailable without hiding the refresh result", async () => {
    const agentRoot = makeAgentRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_startup",
      now: () => new Date("2026-06-08T20:16:00.000Z"),
      createReceiptId: () => "sentinel-git-unavailable",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: false, error: "spawn git ENOENT" }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "warn",
      severity: "warn",
      verdictImpact: "watch",
      summary: "bundle git status unavailable: spawn git ENOENT",
      source: {
        kind: "git",
        locator: "git status --porcelain=v1 -uall",
      },
      repair: {
        actor: "agent-runnable",
        kind: "bundle-cleanup",
        command: "git status --porcelain=v1 -uall",
      },
    })
  })

  it("treats packaged non-git bundles as clean for default bundle checks", async () => {
    const agentRoot = makeAgentRoot()
    expect(fs.existsSync(path.join(agentRoot, ".git"))).toBe(false)
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:16:30.000Z"),
      createReceiptId: () => "sentinel-packaged-no-git",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
    })

    expect(receipt.verdict).toBe("ready")
    expect(signal(receipt.signals, "bundle:git")).toMatchObject({
      status: "pass",
      severity: "info",
      verdictImpact: "none",
      summary: "bundle git status clean",
    })
  })

  it("surfaces default git status execution failures for git-backed bundles", async () => {
    const agentRoot = makeAgentRoot()
    fs.mkdirSync(path.join(agentRoot, ".git"))
    const originalPath = process.env.PATH
    process.env.PATH = fs.mkdtempSync(path.join(os.tmpdir(), "context-loss-no-git-path-"))
    try {
      const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
        trigger: "daemon_health",
        now: () => new Date("2026-06-08T20:16:30.000Z"),
        createReceiptId: () => "sentinel-default-git-error",
        providerVisibility: providerVisibility(),
        daemonHealthResults: okHealth(),
      })
      expect(receipt.verdict).toBe("watch")
      expect(signal(receipt.signals, "bundle:git").summary).toContain("bundle git status unavailable:")
    } finally {
      process.env.PATH = originalPath
    }
  })

  it("reads empty Sentinel state and formats null/unavailable views without creating files", () => {
    const agentRoot = makeAgentRoot()
    const paths = contextLossSentinelPaths(agentRoot)

    const view = readContextLossSentinelView(agentRoot, { limit: 5 })

    expect(view).toEqual({
      schemaVersion: 1,
      latest: null,
      latestReady: null,
      history: [],
      degraded: { issues: [] },
    })
    expect(formatContextLossSentinelText(null)).toBe("Recovery Sentinel - unavailable")
    expect(formatContextLossSentinelText(view)).toBe("Recovery Sentinel - unavailable")
    expect(formatContextLossSentinelText({ ...view, degraded: { issues: ["latest.json unreadable"] } }))
      .toContain("degraded: latest.json unreadable")
    expect(JSON.parse(formatContextLossSentinelJson(null))).toBeNull()
    expect(fs.existsSync(paths.rootDir)).toBe(false)
  })

  it("formats latest-only and latest-ready-only read views without mutating Sentinel state", async () => {
    const blockedRoot = makeAgentRoot()
    const blockedReceipt = await refreshContextLossSentinel("slugger", blockedRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-09T20:12:00.000Z"),
      createReceiptId: () => "sentinel-latest-only-blocked",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", error: "provider down" },
        }),
        configuredLane("inner"),
      ]),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const latestOnlyView = readContextLossSentinelView(blockedRoot, { limit: 5 })

    expect(latestOnlyView.latest?.id).toBe(blockedReceipt.id)
    expect(latestOnlyView.latestReady).toBeNull()
    expect(formatContextLossSentinelText(latestOnlyView)).toContain("latest-ready: unavailable")

    const latestReadyRoot = makeAgentRoot()
    const readyReceipt = await refreshContextLossSentinel("slugger", latestReadyRoot, {
      trigger: "manual_cli",
      now: () => new Date("2026-06-09T20:13:00.000Z"),
      createReceiptId: () => "sentinel-latest-ready-only",
      providerVisibility: providerVisibility(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(latestReadyRoot)
    fs.unlinkSync(paths.latest)
    const before = fs.statSync(paths.latestReady).mtimeMs
    const latestReadyOnlyView = readContextLossSentinelView(latestReadyRoot, { limit: 5 })
    const formatted = formatContextLossSentinelText(latestReadyOnlyView)

    expect(latestReadyOnlyView.latest).toBeNull()
    expect(latestReadyOnlyView.latestReady?.id).toBe(readyReceipt.id)
    expect(formatted).toContain("sentinel-latest-ready-only")
    expect(formatted).toContain("trigger: manual_cli")
    expect(formatted).toContain("history: 1 receipt")
    expect(fs.statSync(paths.latestReady).mtimeMs).toBe(before)
  })

  it("covers default refresh dependencies, generated ids, session/manual triggers, and unavailable latest-ready formatting", async () => {
    const agentRoot = makeNamedBundleRoot()

    const sessionReceipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "session_start",
      now: () => new Date("2026-06-09T20:16:00.000Z"),
      homeDir: agentRoot,
    })

    expect(sessionReceipt.id).toMatch(/^sentinel-/)
    expect(new Date(sessionReceipt.generatedAt).toString()).not.toBe("Invalid Date")
    expect(sessionReceipt.verdict).toBe("watch")
    expect(signal(sessionReceipt.signals, "provider:outward").summary).toBe("outward credentials not loaded for minimax")
    expect(signal(sessionReceipt.signals, "provider:inner").summary).toBe("inner credentials not loaded for anthropic")
    expect(signal(sessionReceipt.signals, "bundle:git").summary).toBe("bundle git status clean")
    expect(readContextLossSentinelView(agentRoot, { limit: 1 }).latest?.trigger).toBe("session_start")

    const manualReceipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "manual_cli",
      now: () => new Date("2026-06-09T20:17:00.000Z"),
      createReceiptId: () => "sentinel-manual-ready",
      providerVisibility: providerVisibility(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(manualReceipt.verdict).toBe("ready")
    expect(readContextLossSentinelView(agentRoot, { limit: 2 }).latest?.trigger).toBe("manual_cli")
    expect(formatContextLossSentinelText(manualReceipt)).toContain("trigger: manual_cli")
  })

  it("tracks gauntlet watch and first blocked receipts without a latest-ready fallback", async () => {
    const watchRoot = makeAgentRoot()
    writeReadyResume(watchRoot, {
      currentAsk: {
        value: "recover stale work",
        confidence: "stale_risky",
        sourceEventIds: ["fr-stale"],
      },
    })

    const watchReceipt = await refreshContextLossSentinel("slugger", watchRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:18:00.000Z"),
      createReceiptId: () => "sentinel-gauntlet-watch",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(watchReceipt.verdict).toBe("watch")
    expect(signal(watchReceipt.signals, "gauntlet:context-loss")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
    })

    const blockedRoot = makeAgentRoot()
    writeFlightRecorderResume(blockedRoot, {
      ...readyResume(),
      hasCompleteState: false,
      canContinue: false,
      missing: ["currentAsk"],
      currentAsk: { value: null, confidence: "unknown", sourceEventIds: [] },
      nextSafeAction: { value: null, stopBefore: [], sourceEventIds: [] },
    })

    const blockedReceipt = await refreshContextLossSentinel("slugger", blockedRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:19:00.000Z"),
      createReceiptId: () => "sentinel-first-blocked",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(blockedReceipt.verdict).toBe("blocked")
    expect(blockedReceipt.latestReadyLocator).toBeNull()
    expect(signal(blockedReceipt.signals, "gauntlet:context-loss")).toMatchObject({
      status: "fail",
      verdictImpact: "blocked",
    })
    expect(formatContextLossSentinelText(blockedReceipt)).toContain("latest-ready: unavailable")
  })

  it.each(["settled", "rested"] as const)(
    "treats a completed %s turn waiting for new input as ready instead of blocked",
    async (outcome) => {
    const agentRoot = makeAgentRoot()
    writeFlightRecorderResume(agentRoot, {
      ...readyResume(),
      canContinue: false,
      nextSafeAction: {
        value: "inspect the latest session and wait for new input before acting",
        stopBefore: ["acting on stale context"],
        sourceEventIds: [`fr-${outcome}-turn`],
      },
      blockedBecause: [`turn outcome ${outcome}; wait for new input before acting`],
      lastSafeCheckpoint: {
        turnId: null,
        sessionRef: "telegram/session",
        recordedAt: "2026-08-28T01:45:34.331Z",
        sourceEventIds: [`fr-${outcome}-turn`],
      },
    })

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-08-28T01:45:40.000Z"),
      createReceiptId: () => `sentinel-${outcome}-turn-ready`,
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(receipt.verdict).toBe("ready")
    expect(receipt.gauntlet.failedChecks).not.toContain("next_safe_action")
    expect(receipt.gauntlet.failedChecks).not.toContain("stale_guard")
    },
  )

  it("says it has no cause of its own while it only repeats a critical daemon result to an idle agent", async () => {
    const agentRoot = makeAgentRoot()
    recordFlightRecorderEvent(agentRoot, {
      id: "fr-idle-turn",
      kind: "turn_end",
      recordedAt: "2026-08-28T01:45:34.331Z",
      summary: "turn settled",
      nextSafeAction: "inspect the latest session and wait for new input before acting",
      blockedBecause: ["turn outcome settled; wait for new input before acting"],
    })
    const refresh = (minute: number, results: DaemonHealthResult[]) => refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date(Date.parse("2026-08-28T01:46:00.000Z") + minute * 60_000),
      createReceiptId: () => `sentinel-idle-${minute}`,
      providerVisibility: providerVisibility(),
      daemonHealthResults: results,
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const diskFull: DaemonHealthResult[] = [{ name: "disk-space", status: "critical", message: "disk is full" }]

    for (const minute of [0, 1, 2]) expect(contextLossSentinelRepeatsHealth(await refresh(minute, diskFull))).toBe(true)
    expect(contextLossSentinelRepeatsHealth(await refresh(3, okHealth()))).toBe(true)
    recordFlightRecorderEvent(agentRoot, {
      id: "fr-stuck-turn",
      kind: "turn_end",
      recordedAt: "2026-08-28T01:49:30.000Z",
      summary: "turn stopped",
      nextSafeAction: "ask for the missing file",
      blockedBecause: ["the source file is missing"],
    })
    const broken = await refresh(4, diskFull)
    expect(broken.gauntlet.verdict).toBe("blocked")
    expect(contextLossSentinelRepeatsHealth(broken)).toBe(false)
  })

  it("records blocked Sentinel receipts as flight-recorder blocker events", async () => {
    const agentRoot = makeAgentRoot()

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "provider_failover",
      now: () => new Date("2026-06-08T20:19:15.000Z"),
      createReceiptId: () => "sentinel-provider-blocked-event",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:19:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    const eventsPath = path.join(agentRoot, "arc", "flight-recorder", "events", "2026-06-08.jsonl")
    const events = fs.readFileSync(eventsPath, "utf-8")
      .trim()
      .split(/\r?\n/)
      .map((line) => JSON.parse(line) as Record<string, unknown>)
    const blockerEvent = events.find((event) => event.kind === "blocker_detected")

    expect(receipt.verdict).toBe("blocked")
    expect(blockerEvent).toMatchObject({
      kind: "blocker_detected",
      recordedAt: "2026-06-08T20:19:15.000Z",
      summary: "context-loss Sentinel blocked recovery",
      blockedBecause: expect.arrayContaining([
        expect.stringContaining("provider:outward"),
      ]),
      producedRefs: [{
        kind: "arc",
        locator: receipt.receiptLocator,
      }],
      meta: {
        source: "context-loss-sentinel",
        receiptId: receipt.id,
        trigger: "provider_failover",
      },
    })
    const resume = readFlightRecorderResume(agentRoot)
    expect(resume.canContinue).toBe(false)
    expect(resume.blockedBecause).toEqual(expect.arrayContaining([
      expect.stringContaining("context-loss Sentinel blocked"),
    ]))
  })

  it("does not record blocker events for blocked receipts that lose the latest race", async () => {
    const agentRoot = makeAgentRoot()

    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:25:00.000Z"),
      createReceiptId: () => "sentinel-latest-ready-winner",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const staleBlocked = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "provider_failover",
      now: () => new Date("2026-06-08T20:24:00.000Z"),
      createReceiptId: () => "sentinel-stale-blocked-loser",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:24:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(staleBlocked.verdict).toBe("blocked")
    expect(readContextLossSentinelView(agentRoot).latest?.id).toBe("sentinel-latest-ready-winner")
    const eventsPath = path.join(agentRoot, "arc", "flight-recorder", "events", "2026-06-08.jsonl")
    expect(fs.existsSync(eventsPath)).toBe(false)
    expect(readFlightRecorderResume(agentRoot).canContinue).toBe(true)
  })

  it("reports warn-level sense probes and singular dirty git entries", async () => {
    const agentRoot = makeAgentRoot()
    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:19:30.000Z"),
      createReceiptId: () => "sentinel-warn-sense",
      providerVisibility: providerVisibility(),
      daemonHealthResults: [
        ...okHealth(),
        {
          name: "sense-probe:mail",
          status: "warn",
          message: "mail backlog is stale",
        },
        {
          name: "sense-probe:voice",
          status: "ok",
          message: "voice healthy",
        },
      ],
      gitStatus: () => ({ ok: true, porcelain: " M agent.json\n" }),
    })

    expect(receipt.verdict).toBe("watch")
    expect(signal(receipt.signals, "sense:sense-probe:mail")).toMatchObject({
      status: "warn",
      severity: "warn",
      verdictImpact: "watch",
    })
    expect(signal(receipt.signals, "sense:sense-probe:voice")).toMatchObject({
      status: "pass",
      severity: "info",
      verdictImpact: "none",
    })
    expect(signal(receipt.signals, "bundle:git").summary).toContain("1 uncommitted git status entry")
  })

  it("uses deterministic id tie-breaking and fails active locks without deleting someone else's lock", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:20:30.000Z"),
      createReceiptId: () => "sentinel-z",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:20:30.000Z"),
      createReceiptId: () => "sentinel-a",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    expect(readContextLossSentinelView(agentRoot).latest?.id).toBe("sentinel-z")

    const ascendingTieRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", ascendingTieRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:20:30.000Z"),
      createReceiptId: () => "sentinel-a",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    await refreshContextLossSentinel("slugger", ascendingTieRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:20:30.000Z"),
      createReceiptId: () => "sentinel-z",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    expect(readContextLossSentinelView(ascendingTieRoot).latest?.id).toBe("sentinel-z")

    const errorRoot = makeAgentRoot()
    const errorPaths = contextLossSentinelPaths(errorRoot)
    fs.mkdirSync(errorPaths.rootDir, { recursive: true })
    fs.chmodSync(errorPaths.rootDir, 0o500)
    try {
      await expect(refreshContextLossSentinel("slugger", errorRoot, {
        trigger: "daemon_health",
        now: () => new Date("2026-06-08T20:20:55.000Z"),
        createReceiptId: () => "sentinel-write-error",
        providerVisibility: providerVisibility(),
        daemonHealthResults: okHealth(),
        gitStatus: () => ({ ok: true, porcelain: "" }),
      })).rejects.toThrow()
    } finally {
      fs.chmodSync(errorPaths.rootDir, 0o700)
    }
  })

  it("protects latest and latest-ready from out-of-order concurrent refresh writes", async () => {
    const agentRoot = makeAgentRoot()

    const older = refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:20:00.000Z"),
      createReceiptId: () => "sentinel-older-slow",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
      delayBeforeWriteMs: 40,
    })
    const newer = refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:21:00.000Z"),
      createReceiptId: () => "sentinel-newer-fast",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    await Promise.all([older, newer])

    const view = readContextLossSentinelView(agentRoot, { limit: 10 })
    expect(view.latest?.id).toBe("sentinel-newer-fast")
    expect(view.latestReady?.id).toBe("sentinel-newer-fast")
    expect(view.history.map((entry) => entry.id)).toEqual([
      "sentinel-newer-fast",
      "sentinel-older-slow",
    ])
  })

  it("keeps latest and latest-ready correct when ready and blocked refreshes interleave", async () => {
    const agentRoot = makeAgentRoot()

    await Promise.all([
      refreshContextLossSentinel("slugger", agentRoot, {
        trigger: "post_turn",
        now: () => new Date("2026-06-08T20:22:00.000Z"),
        createReceiptId: () => "sentinel-ready-slow",
        providerVisibility: providerVisibility(),
        daemonHealthResults: okHealth(),
        gitStatus: () => ({ ok: true, porcelain: "" }),
        delayBeforeWriteMs: 40,
      }),
      refreshContextLossSentinel("slugger", agentRoot, {
        trigger: "daemon_health",
        now: () => new Date("2026-06-08T20:23:00.000Z"),
        createReceiptId: () => "sentinel-blocked-fast",
        providerVisibility: providerVisibility([
          configuredLane("outward", {
            readiness: { status: "failed", checkedAt: "2026-06-08T20:23:00.000Z", error: "MiniMax 503" },
          }),
          configuredLane("inner"),
        ]),
        daemonHealthResults: okHealth(),
        gitStatus: () => ({ ok: true, porcelain: "" }),
      }),
    ])

    const view = readContextLossSentinelView(agentRoot, { limit: 10 })
    expect(view.latest?.id).toBe("sentinel-blocked-fast")
    expect(view.latestReady?.id).toBe("sentinel-ready-slow")
    expect(view.latest?.latestReadyLocator).toBe("arc/flight-recorder/context-loss-sentinel/latest-ready.json")
    expect(view.latest?.recoveryAnchor.kind).toBe("latest-ready")
    expect(view.latest?.resumeSnapshot.currentAsk.value).toBe("keep the Arc updated even if the transcript disappears")
    expect(formatContextLossSentinelText(view)).toContain("history: 2 receipts")

    await Promise.all([
      refreshContextLossSentinel("slugger", agentRoot, {
        trigger: "provider_failover",
        now: () => new Date("2026-06-08T20:24:00.000Z"),
        createReceiptId: () => "sentinel-blocked-slow",
        providerVisibility: providerVisibility([
          configuredLane("outward"),
          configuredLane("inner", {
            credential: { status: "missing", repairCommand: "ouro auth --agent slugger --provider anthropic" },
          }),
        ]),
        daemonHealthResults: okHealth(),
        gitStatus: () => ({ ok: true, porcelain: "" }),
        delayBeforeWriteMs: 40,
      }),
      refreshContextLossSentinel("slugger", agentRoot, {
        trigger: "post_turn",
        now: () => new Date("2026-06-08T20:25:00.000Z"),
        createReceiptId: () => "sentinel-ready-fast",
        providerVisibility: providerVisibility(),
        daemonHealthResults: okHealth(),
        gitStatus: () => ({ ok: true, porcelain: "" }),
      }),
    ])

    const nextView = readContextLossSentinelView(agentRoot, { limit: 10 })
    expect(nextView.latest?.id).toBe("sentinel-ready-fast")
    expect(nextView.latestReady?.id).toBe("sentinel-ready-fast")
    expect(nextView.history.map((entry) => entry.id)).toEqual([
      "sentinel-blocked-fast",
      "sentinel-ready-slow",
      "sentinel-ready-fast",
      "sentinel-blocked-slow",
    ])
  })

  it("lets two processes refresh at the same time past a leftover lock, and the next refresh is the latest", async () => {
    const agentRoot = makeAgentRoot()
    const paths = contextLossSentinelPaths(agentRoot)
    const helperPath = path.join(process.cwd(), "src", "__tests__", "heart", "context-loss-sentinel-child-process.test.ts")
    const refresh = (id: string, at: string) => refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn", now: () => new Date(at), createReceiptId: () => id,
      providerVisibility: providerVisibility(), daemonHealthResults: okHealth(), gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const seed = await refresh("sentinel-overlap-seed", "2026-06-08T20:00:00.000Z")
    // At the retention limit, so both processes prune on every refresh.
    for (let index = 0; index < 512; index += 1) {
      const id = `sentinel-overlap-old-${String(index).padStart(3, "0")}`
      const receipt = copySentinelReceipt(seed, id, new Date(Date.parse("2026-06-08T19:00:00.000Z") + index * 1_000).toISOString())
      fs.writeFileSync(path.join(paths.receiptsDir, `${id}.json`), JSON.stringify(receipt), "utf-8")
    }
    fs.writeFileSync(path.join(paths.rootDir, ".write.lock"), "", "utf-8")

    const rounds = 12
    const names = ["sentinel-process-a", "sentinel-process-b"]
    await Promise.all(names.map((id, index) => runChildVitest(helperPath, {
      SENTINEL_AGENT_ROOT: agentRoot,
      SENTINEL_RECEIPT_ID: id,
      SENTINEL_GENERATED_AT: `2026-06-08T20:30:00.${index}00Z`,
      SENTINEL_TRIGGER: "post_turn",
      SENTINEL_ROUNDS: String(rounds),
      SENTINEL_PEER_ID: names[1 - index],
    })))

    const view = readContextLossSentinelView(agentRoot, { limit: 100 })
    expect(view.degraded.issues).toEqual([])
    expect(view.latest?.id).toMatch(/^sentinel-process-[ab]-/)
    expect(view.latestReady?.id).toMatch(/^sentinel-process-[ab]-/)
    expect(view.history).toHaveLength(1 + 2 * rounds)
    expect(fs.readdirSync(paths.rootDir).filter((name) => name.endsWith(".tmp"))).toEqual([])

    await refresh("sentinel-after-overlap", "2026-06-08T21:00:00.000Z")
    const after = readContextLossSentinelView(agentRoot, { limit: 1 })
    expect(after.latest?.id).toBe("sentinel-after-overlap")
    expect(after.latestReady?.id).toBe("sentinel-after-overlap")
    expect(sentinelReceiptDetailFileNames(agentRoot)).toHaveLength(512)
  }, 60_000)

  it("puts right a flight recorder that an overlapping refresh left disagreeing with an unchanged receipt", async () => {
    const health = (root: string, minute: number, status: "ok" | "warn" | "critical") => refreshContextLossSentinel("slugger", root, {
      trigger: "daemon_health", now: () => new Date(Date.parse("2026-06-08T20:00:00.000Z") + minute * 60_000), createReceiptId: () => `sentinel-agree-${minute}`,
      providerVisibility: providerVisibility(), daemonHealthResults: [{ name: "disk-space", status, message: "disk" }], gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const eventsOf = (root: string) => fs.readFileSync(path.join(root, "arc", "flight-recorder", "events", "2026-06-08.jsonl"), "utf-8")

    // The other process cleared the blocker after this one recorded it.
    const clearedRoot = makeAgentRoot()
    await health(clearedRoot, 0, "ok")
    const blocked = await health(clearedRoot, 1, "critical")
    expect(blocked.verdict).toBe("blocked")
    recordFlightRecorderEvent(clearedRoot, { id: "fr-late-recovery", kind: "agent_note", recordedAt: "2026-06-08T20:01:01.000Z", summary: "late", blockedBecause: [] })
    expect((await health(clearedRoot, 2, "critical")).id).toBe(blocked.id)
    expect(readFlightRecorderResume(clearedRoot).canContinue).toBe(false)
    const settled = eventsOf(clearedRoot)
    await health(clearedRoot, 3, "critical")
    expect(eventsOf(clearedRoot)).toBe(settled)

    // The other process recorded its blocker after this one had found nothing to clear.
    const blockedRoot = makeAgentRoot()
    await health(blockedRoot, 0, "ok")
    const watch = await health(blockedRoot, 1, "warn")
    expect(watch.verdict).toBe("watch")
    recordFlightRecorderEvent(blockedRoot, {
      id: "fr-late-blocker", kind: "blocker_detected", recordedAt: "2026-06-08T20:01:01.000Z", summary: "late",
      blockedBecause: ["context-loss Sentinel blocked: provider:outward failed"], meta: { source: "context-loss-sentinel" },
    })
    expect((await health(blockedRoot, 2, "warn")).id).toBe(watch.id)
    expect(readFlightRecorderResume(blockedRoot).blockedBecause).toEqual([])
    expect(readFlightRecorderResume(blockedRoot).canContinue).toBe(true)
  })

  it("does not self-poison future refreshes on Sentinel-authored blocker events", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:40:00.000Z"),
      createReceiptId: () => "sentinel-ready-anchor",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    recordFlightRecorderEvent(agentRoot, {
      id: "fr-sentinel-blocker",
      kind: "blocker_detected",
      recordedAt: "2026-06-08T20:41:00.000Z",
      summary: "Context-loss Sentinel blocked recovery",
      blockedBecause: ["context-loss Sentinel blocked: provider:outward failed"],
      producedRefs: [{
        kind: "arc",
        locator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-blocked.json",
      }],
      meta: {
        source: "context-loss-sentinel",
        receiptId: "sentinel-blocked",
      },
    })
    fs.appendFileSync(
      path.join(agentRoot, "arc", "flight-recorder", "events", "2026-06-08.jsonl"),
      "not-json\n",
      "utf-8",
    )

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:42:00.000Z"),
      createReceiptId: () => "sentinel-after-self-blocker",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(receipt.verdict).toBe("ready")
    expect(receipt.gauntlet.failedChecks).not.toContain("stale_guard")
    expect(receipt.recoveryAnchor).toMatchObject({
      kind: "latest-ready",
      currentAsk: "keep the Arc updated even if the transcript disappears",
      nextSafeAction: "refresh Sentinel and continue from the latest-ready anchor",
    })
    const recoveredResume = readFlightRecorderResume(agentRoot)
    expect(recoveredResume.canContinue).toBe(true)
    expect(recoveredResume.blockedBecause).toEqual([])
    expect(recoveredResume.lastSafeCheckpoint.sourceEventIds).toEqual(["fr-sentinel-after-self-blocker-recovered"])
    expect(fs.readFileSync(path.join(agentRoot, "arc", "flight-recorder", "events", "2026-06-08.jsonl"), "utf-8"))
      .toContain("context-loss Sentinel cleared its prior recovery blocker")
    writeFlightRecorderResume(agentRoot, {
      ...readyResume(),
      hasCompleteState: false,
      canContinue: false,
      missing: ["currentAsk"],
      currentAsk: { value: null, confidence: "unknown", sourceEventIds: [] },
      nextSafeAction: { value: null, stopBefore: [], sourceEventIds: [] },
      blockedBecause: ["context-loss Sentinel blocked without source event ids"],
      lastSafeCheckpoint: {
        ...readyResume().lastSafeCheckpoint,
        sourceEventIds: [],
      },
    })

    const noEventIds = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:42:30.000Z"),
      createReceiptId: () => "sentinel-after-empty-event-ids",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(noEventIds.verdict).toBe("blocked")
    expect(noEventIds.recoveryAnchor.kind).toBe("flight-recorder")

    recordFlightRecorderEvent(agentRoot, {
      id: "fr-human-blocker-mentioning-sentinel",
      kind: "blocker_detected",
      recordedAt: "2026-06-08T20:43:00.000Z",
      summary: "Human blocker mentioning context-loss Sentinel",
      blockedBecause: ["human asked to stop until context-loss Sentinel plan is reviewed"],
      producedRefs: [{
        kind: "arc",
        locator: "arc/notes/human-blocker.json",
      }],
      meta: {
        source: "human",
      },
    })

    const humanBlocked = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:44:00.000Z"),
      createReceiptId: () => "sentinel-after-human-blocker",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(humanBlocked.verdict).toBe("blocked")
    expect(humanBlocked.gauntlet.failedChecks).toContain("stale_guard")
    expect(humanBlocked.recoveryAnchor.kind).toBe("flight-recorder")

    const inheritedBlockerRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", inheritedBlockerRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:45:00.000Z"),
      createReceiptId: () => "sentinel-inherited-ready-anchor",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    await refreshContextLossSentinel("slugger", inheritedBlockerRoot, {
      trigger: "provider_failover",
      now: () => new Date("2026-06-08T20:46:00.000Z"),
      createReceiptId: () => "sentinel-inherited-blocker",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:46:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    recordFlightRecorderEvent(inheritedBlockerRoot, {
      id: "fr-ordinary-after-sentinel-blocker",
      kind: "claim_recorded",
      recordedAt: "2026-06-08T20:47:00.000Z",
      summary: "ordinary claim event inherits the active blocker",
      producedRefs: [{
        kind: "claim",
        locator: "arc/claims/claim-after-sentinel-blocker.json",
      }],
    })

    const inheritedBlockerRecovery = await refreshContextLossSentinel("slugger", inheritedBlockerRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:48:00.000Z"),
      createReceiptId: () => "sentinel-after-inherited-self-blocker",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(inheritedBlockerRecovery.verdict).toBe("ready")
    expect(inheritedBlockerRecovery.gauntlet.failedChecks).not.toContain("stale_guard")
    expect(inheritedBlockerRecovery.recoveryAnchor.kind).toBe("latest-ready")
    expect(readFlightRecorderResume(inheritedBlockerRoot).canContinue).toBe(true)
    expect(readFlightRecorderResume(inheritedBlockerRoot).blockedBecause).toEqual([])

    const missingEventsRoot = makeAgentRoot()
    fs.rmSync(path.join(missingEventsRoot, "arc", "flight-recorder", "events"), { recursive: true, force: true })
    writeFlightRecorderResume(missingEventsRoot, {
      ...readyResume(),
      hasCompleteState: false,
      canContinue: false,
      missing: ["nextSafeAction"],
      nextSafeAction: { value: null, stopBefore: [], sourceEventIds: [] },
      blockedBecause: ["context-loss Sentinel text appears in a human-authored stale checkpoint"],
      lastSafeCheckpoint: {
        ...readyResume().lastSafeCheckpoint,
        sourceEventIds: ["fr-missing-event-file"],
      },
    })

    const missingEvents = await refreshContextLossSentinel("slugger", missingEventsRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:45:00.000Z"),
      createReceiptId: () => "sentinel-after-missing-events-root",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(missingEvents.verdict).toBe("blocked")
    expect(missingEvents.recoveryAnchor.kind).toBe("flight-recorder")
  })

  it("clears stale Sentinel-authored blockers even when recovered health still has watch-level bundle dirt", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:50:00.000Z"),
      createReceiptId: () => "sentinel-watch-clear-ready-anchor",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    recordFlightRecorderEvent(agentRoot, {
      id: "fr-watch-clear-sentinel-blocker",
      kind: "blocker_detected",
      recordedAt: "2026-06-08T20:51:00.000Z",
      summary: "Context-loss Sentinel blocked recovery",
      blockedBecause: ["context-loss Sentinel blocked: sense probe timed out"],
      producedRefs: [{
        kind: "arc",
        locator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-timeout.json",
      }],
      meta: {
        source: "context-loss-sentinel",
        receiptId: "sentinel-timeout",
      },
    })

    const recovered = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      bundleDirtyGraceMs: 0,
      now: () => new Date("2026-06-08T20:52:00.000Z"),
      createReceiptId: () => "sentinel-watch-clear-recovered",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: " M agent.json" }),
    })

    expect(recovered.verdict).toBe("watch")
    expect(signal(recovered.signals, "bundle:git")).toMatchObject({
      status: "warn",
      verdictImpact: "watch",
    })
    const resume = readFlightRecorderResume(agentRoot)
    expect(resume.canContinue).toBe(true)
    expect(resume.blockedBecause).toEqual([])
    expect(resume.lastSafeCheckpoint.sourceEventIds).toEqual(["fr-sentinel-watch-clear-recovered-recovered"])
  })

  it("does not clear mixed Sentinel and non-Sentinel blockers", async () => {
    const agentRoot = makeAgentRoot()
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:55:00.000Z"),
      createReceiptId: () => "sentinel-mixed-blocker-ready-anchor",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    recordFlightRecorderEvent(agentRoot, {
      id: "fr-mixed-sentinel-blocker",
      kind: "blocker_detected",
      recordedAt: "2026-06-08T20:56:00.000Z",
      summary: "Context-loss Sentinel blocked recovery",
      blockedBecause: ["context-loss Sentinel blocked: sense probe timed out"],
      producedRefs: [{
        kind: "arc",
        locator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-timeout.json",
      }],
      meta: {
        source: "context-loss-sentinel",
        receiptId: "sentinel-timeout",
      },
    })
    recordFlightRecorderEvent(agentRoot, {
      id: "fr-mixed-human-blocker",
      kind: "blocker_detected",
      recordedAt: "2026-06-08T20:56:30.000Z",
      summary: "Human asked the agent to wait",
      blockedBecause: ["human asked the agent to wait"],
      producedRefs: [{
        kind: "arc",
        locator: "arc/notes/human-wait.json",
      }],
      meta: {
        source: "human",
      },
    })
    writeFlightRecorderResume(agentRoot, {
      ...readFlightRecorderResume(agentRoot),
      hasCompleteState: true,
      canContinue: false,
      missing: [],
      blockedBecause: [
        "context-loss Sentinel blocked: sense probe timed out",
        "human asked the agent to wait",
      ],
      lastSafeCheckpoint: {
        turnId: "turn-mixed",
        sessionRef: "codex/session",
        recordedAt: "2026-06-08T20:56:30.000Z",
        sourceEventIds: ["fr-mixed-sentinel-blocker", "fr-mixed-human-blocker"],
      },
    })

    const recovered = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:57:00.000Z"),
      createReceiptId: () => "sentinel-mixed-blocker-recovered-health",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(recovered.verdict).toBe("blocked")
    expect(recovered.recoveryAnchor.kind).toBe("flight-recorder")
    const resume = readFlightRecorderResume(agentRoot)
    expect(resume.canContinue).toBe(false)
    expect(resume.blockedBecause).toEqual([
      "context-loss Sentinel blocked: sense probe timed out",
      "human asked the agent to wait",
    ])
  })

  it("does not clear blocker text when its source event did not introduce a blocker", async () => {
    const agentRoot = makeAgentRoot()
    recordFlightRecorderEvent(agentRoot, {
      id: "fr-non-blocker-source",
      kind: "claim_recorded",
      recordedAt: "2026-06-08T20:58:00.000Z",
      summary: "ordinary source event",
      producedRefs: [{
        kind: "claim",
        locator: "arc/claims/non-blocker-source.json",
      }],
    })
    writeFlightRecorderResume(agentRoot, {
      ...readFlightRecorderResume(agentRoot),
      hasCompleteState: true,
      canContinue: false,
      missing: [],
      blockedBecause: ["context-loss Sentinel blocked text without blocker provenance"],
      lastSafeCheckpoint: {
        turnId: "turn-non-blocker-source",
        sessionRef: "codex/session",
        recordedAt: "2026-06-08T20:58:00.000Z",
        sourceEventIds: ["fr-non-blocker-source"],
      },
    })

    const recovered = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:59:00.000Z"),
      createReceiptId: () => "sentinel-non-blocker-source-recovered-health",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(recovered.verdict).toBe("blocked")
    expect(recovered.recoveryAnchor.kind).toBe("flight-recorder")
    const resume = readFlightRecorderResume(agentRoot)
    expect(resume.canContinue).toBe(false)
    expect(resume.blockedBecause).toEqual(["context-loss Sentinel blocked text without blocker provenance"])
  })

  it("reports malformed receipts as degraded read state instead of mutating them", () => {
    const agentRoot = makeAgentRoot()
    const paths = contextLossSentinelPaths(agentRoot)
    fs.mkdirSync(paths.historyDir, { recursive: true })
    fs.writeFileSync(paths.latest, "{", "utf-8")
    fs.writeFileSync(paths.latestReady, `${JSON.stringify({ schemaVersion: 1, id: 12 })}\n`, "utf-8")
    fs.writeFileSync(path.join(paths.historyDir, "2026-06-08.jsonl"), "{\"id\":\"ok-but-malformed\"}\nnot-json\n", "utf-8")
    const latestMtime = fs.statSync(paths.latest).mtimeMs

    const view = readContextLossSentinelView(agentRoot, { limit: 5 })

    expect(view.latest).toBeNull()
    expect(view.latestReady).toBeNull()
    expect(view.history).toEqual([])
    expect(view.degraded.issues.join("\n")).toContain("latest.json unreadable")
    expect(view.degraded.issues.join("\n")).toContain("latest-ready.json malformed")
    expect(view.degraded.issues.join("\n")).toContain("history/2026-06-08.jsonl line 1 malformed")
    expect(view.degraded.issues.join("\n")).toContain("history/2026-06-08.jsonl line 2 unreadable")
    expect(fs.statSync(paths.latest).mtimeMs).toBe(latestMtime)
  })

  it("ignores semantically non-ready latest-ready receipts", async () => {
    const agentRoot = makeAgentRoot()
    const ready = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:48:00.000Z"),
      createReceiptId: () => "sentinel-semantic-ready",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    fs.writeFileSync(paths.latestReady, `${JSON.stringify({
      ...ready,
      id: "sentinel-semantic-blocked-in-latest-ready",
      verdict: "blocked",
      summary: "this structurally valid receipt must not be trusted as latest-ready",
    }, null, 2)}\n`, "utf-8")

    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latestReady).toBeNull()
    expect(view.degraded.issues.join("\n")).toContain("latest-ready.json is not a ready receipt")

    const blocked = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:49:00.000Z"),
      createReceiptId: () => "sentinel-after-semantic-bad-latest-ready",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:49:00.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(blocked.verdict).toBe("blocked")
    expect(blocked.latestReadyLocator).toBeNull()
    expect(blocked.recoveryAnchor.kind).toBe("flight-recorder")
  })

  it("ignores contradictory ready latest-ready receipts", async () => {
    const agentRoot = makeAgentRoot()
    const ready = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:49:30.000Z"),
      createReceiptId: () => "sentinel-contradictory-ready",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    fs.writeFileSync(paths.latestReady, `${JSON.stringify({
      ...ready,
      gauntlet: {
        ...ready.gauntlet,
        verdict: "blocked",
        failedChecks: ["current_ask"],
      },
      signals: [{
        ...ready.signals[0],
        status: "fail",
        severity: "critical",
        verdictImpact: "blocked",
        summary: "contradictory blocker",
      }],
    }, null, 2)}\n`, "utf-8")

    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latestReady).toBeNull()
    expect(view.degraded.issues.join("\n")).toContain("latest-ready.json is not a semantically ready receipt")
  })

  it("ignores latest-ready receipts with unsafe resume snapshots", async () => {
    const agentRoot = makeAgentRoot()
    const ready = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:49:45.000Z"),
      createReceiptId: () => "sentinel-unsafe-snapshot-ready",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const paths = contextLossSentinelPaths(agentRoot)
    fs.writeFileSync(paths.latestReady, `${JSON.stringify({
      ...ready,
      resumeSnapshot: {
        ...ready.resumeSnapshot,
        canContinue: false,
        hasCompleteState: false,
        currentAsk: { value: null, confidence: "unknown", sourceEventIds: [] },
        nextSafeAction: { value: null, stopBefore: [], sourceEventIds: [] },
        blockedBecause: ["snapshot says the agent cannot continue"],
        recorderHealth: { status: "degraded", issues: ["corrupt resume snapshot"] },
      },
    }, null, 2)}\n`, "utf-8")

    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(view.latestReady).toBeNull()
    expect(view.degraded.issues.join("\n")).toContain("latest-ready.json is not a semantically ready receipt")

    const blocked = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:49:50.000Z"),
      createReceiptId: () => "sentinel-after-unsafe-snapshot",
      providerVisibility: providerVisibility([
        configuredLane("outward", {
          readiness: { status: "failed", checkedAt: "2026-06-08T20:49:50.000Z", error: "MiniMax 503" },
        }),
        configuredLane("inner"),
      ]),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(blocked.verdict).toBe("blocked")
    expect(blocked.latestReadyLocator).toBeNull()
    expect(blocked.recoveryAnchor.kind).toBe("flight-recorder")
    expect(blocked.resumeSnapshot.currentAsk.value).toBe("keep the Arc updated even if the transcript disappears")
  })

  it("replaces structurally valid receipts with invalid timestamps during repair", async () => {
    const agentRoot = makeAgentRoot()
    const paths = contextLossSentinelPaths(agentRoot)
    const base = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:49:55.000Z"),
      createReceiptId: () => "sentinel-valid-timestamp-base",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const malformed = {
      ...base,
      id: "sentinel-invalid-generated-at",
      generatedAt: "not-a-date",
      receiptLocator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-invalid-generated-at.json",
    }

    fs.writeFileSync(paths.latest, `${JSON.stringify(malformed, null, 2)}\n`, "utf-8")
    fs.writeFileSync(paths.latestReady, `${JSON.stringify(malformed, null, 2)}\n`, "utf-8")
    fs.writeFileSync(
      path.join(paths.receiptsDir, "sentinel-invalid-generated-at.json"),
      `${JSON.stringify(malformed, null, 2)}\n`,
      "utf-8",
    )

    const repaired = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:50:00.000Z"),
      createReceiptId: () => "sentinel-after-invalid-generated-at",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    const view = readContextLossSentinelView(agentRoot, { limit: 5 })
    expect(repaired.verdict).toBe("ready")
    expect(view.latest?.id).toBe("sentinel-after-invalid-generated-at")
    expect(view.latestReady?.id).toBe("sentinel-after-invalid-generated-at")
    expect(view.degraded.issues.join("\n")).not.toContain("latest.json malformed")
    expect(view.degraded.issues.join("\n")).not.toContain("latest-ready.json malformed")
  })

  it("degrades malformed nested receipt shapes instead of accepting partial disk state", async () => {
    const agentRoot = makeAgentRoot()
    const paths = contextLossSentinelPaths(agentRoot)
    const base = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:50:00.000Z"),
      createReceiptId: () => "sentinel-schema-base",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    const cases: Array<[string, unknown]> = [
      ["not an object", null],
      ["bad signal", { ...base, signals: [null] }],
      ["bad signal source", { ...base, signals: [{ ...base.signals[0], source: null }] }],
      ["bad signal repair", { ...base, signals: [{ ...base.signals[0], repair: null }] }],
      ["bad signal repair actor", {
        ...base,
        signals: [{
          ...base.signals[0],
          repair: {
            actor: "somebody-else",
            kind: "provider-live-check",
            detail: "bad actor",
          },
        }],
      }],
      ["bad recovery anchor", { ...base, recoveryAnchor: null }],
      ["bad gauntlet", { ...base, gauntlet: null }],
      ["bad resume", { ...base, resumeSnapshot: null }],
    ]

    for (const [label, candidate] of cases) {
      fs.writeFileSync(paths.latest, `${JSON.stringify(candidate)}\n`, "utf-8")
      const view = readContextLossSentinelView(agentRoot)

      expect(view.latest, label).toBeNull()
      expect(view.degraded.issues.join("\n"), label).toContain("latest.json malformed")
    }
  })

  it("does not trust malformed latest-ready resume snapshots during self-poison recovery", async () => {
    const agentRoot = makeAgentRoot()
    const paths = contextLossSentinelPaths(agentRoot)
    await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "post_turn",
      now: () => new Date("2026-06-08T20:55:00.000Z"),
      createReceiptId: () => "sentinel-valid-latest-ready",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
    const latestReady = JSON.parse(fs.readFileSync(paths.latestReady, "utf-8")) as Record<string, unknown>
    latestReady.resumeSnapshot = {
      ...(latestReady.resumeSnapshot as Record<string, unknown>),
      currentAsk: {},
    }
    fs.writeFileSync(paths.latestReady, `${JSON.stringify(latestReady, null, 2)}\n`, "utf-8")
    recordFlightRecorderEvent(agentRoot, {
      id: "fr-sentinel-blocker-with-corrupt-latest-ready",
      kind: "blocker_detected",
      recordedAt: "2026-06-08T20:56:00.000Z",
      summary: "Context-loss Sentinel blocked recovery",
      blockedBecause: ["context-loss Sentinel blocked: provider:outward failed"],
      producedRefs: [{
        kind: "arc",
        locator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-blocked.json",
      }],
      meta: {
        source: "context-loss-sentinel",
        receiptId: "sentinel-blocked",
      },
    })

    const receipt = await refreshContextLossSentinel("slugger", agentRoot, {
      trigger: "daemon_health",
      now: () => new Date("2026-06-08T20:57:00.000Z"),
      createReceiptId: () => "sentinel-corrupt-latest-ready-fallback",
      providerVisibility: providerVisibility(),
      daemonHealthResults: okHealth(),
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })

    expect(receipt.verdict).toBe("blocked")
    expect(receipt.recoveryAnchor.kind).toBe("flight-recorder")
    expect(readContextLossSentinelView(agentRoot).latestReady).toBeNull()
  })
})
