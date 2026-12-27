import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { spawn, type ChildProcess } from "node:child_process"

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import { openApprovalStore, type ApprovalStore } from "../../heart/approval-store"
import { waitForApprovalWorker } from "../test-helpers/approval-worker"

const APPROVAL_ID = "11111111-1111-4111-8111-111111111111"
const roots: string[] = []

function makeStorePair() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-continuation-claim-"))
  roots.push(root)
  const databasePath = path.join(root, "approvals.sqlite")
  const options = {
    databasePath,
    now: () => new Date("2026-08-17T17:30:00.000Z"),
    randomUUID: () => APPROVAL_ID,
    randomBytes: (size: number) => Buffer.alloc(size, 0xab),
  }
  return { databasePath, first: openApprovalStore(options), second: openApprovalStore(options), options }
}

function makeSucceeded(store: ApprovalStore): void {
  const prepared = store.prepare({
    toolCallId: "call_restart",
    toolName: "shell",
    arguments: { command: "docker restart calibre-web" },
    schemaDigest: "a".repeat(64),
    toolDigest: "b".repeat(64),
    policyDigest: "c".repeat(64),
    policyId: "shell.docker-lifecycle.v1",
    sessionKey: "telegram:chat-7",
    sessionPath: "/tmp/disposable/session.json",
    baseSessionRevision: "d".repeat(64),
    checkpointDigest: "e".repeat(64),
    requesterId: "friend-ari",
    transport: "telegram",
    transportUserId: "42",
    transportChatId: "7",
    expiresAt: "2026-08-17T18:30:00.000Z",
    frozenAssistantMessage: {
      role: "assistant",
      content: null,
      tool_calls: [{ id: "call_restart", type: "function", function: { name: "shell", arguments: "{\"command\":\"docker restart calibre-web\"}" } }],
    },
  })
  store.activate({ approvalId: APPROVAL_ID, checkpointDigest: "e".repeat(64), suspendedSessionRevision: "f".repeat(64) })
  store.bindPrompt({ approvalId: APPROVAL_ID, transport: "telegram", transportChatId: "7", transportMessageId: "99" })
  const claimed = store.decide({
    approvalId: APPROVAL_ID,
    decisionToken: prepared.decisionToken,
    decision: "approve",
    requesterId: "friend-ari",
    transport: "telegram",
    transportUserId: "42",
    transportChatId: "7",
    transportMessageId: "99",
    sessionKey: "telegram:chat-7",
    ownerId: "execution-owner",
  })
  store.markAttempted({ approvalId: APPROVAL_ID, ownerId: "execution-owner", epoch: claimed.epoch })
  store.complete({ approvalId: APPROVAL_ID, ownerId: "execution-owner", epoch: claimed.epoch, state: "succeeded", result: "restarted" })
}

function continuationWorkerScript(): string {
  return String.raw`
process.send("loading modules")
const ts = require("typescript")
require.extensions[".ts"] = (module, filename) => {
  const source = require("fs").readFileSync(filename, "utf8")
  module._compile(ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, esModuleInterop: true },
    fileName: filename,
  }).outputText, filename)
}
const fs = require("fs")
const storeModule = require(process.argv[1])
process.send("loading core")
const core = require(process.argv[2])
const databasePath = process.argv[3]
const fixturePath = process.argv[4]
const effectsPath = process.argv[5]
const ownerId = process.argv[6]
process.send("opening store")
const store = storeModule.openApprovalStore({ databasePath })
const fixture = JSON.parse(fs.readFileSync(fixturePath, "utf8"))
let continuationClaim
process.send("READY")
process.once("message", async () => {
  try {
    process.send("claim race")
    await core.resumeApprovalContinuation({
      record: store.read(fixture.approvalId),
      checkpoint: fixture.checkpoint,
      currentSessionRevision: fixture.revision,
      sessionMessages: fixture.checkpoint.preCallMessages,
      callbacks: { onTextChunk: () => {} },
      channel: "telegram",
      claimContinuation: () => {
        continuationClaim = store.claimContinuation({ approvalId: fixture.approvalId, ownerId })
        return continuationClaim
      },
      markContinuationMaterialized: () => store.markContinuationMaterialized({
        approvalId: fixture.approvalId, ownerId, epoch: continuationClaim.record.continuationEpoch,
      }),
      markContinuationAttempted: () => store.markContinuationAttempted({
        approvalId: fixture.approvalId, ownerId, epoch: continuationClaim.record.continuationEpoch,
      }),
      completeContinuation: () => store.completeContinuation({
        approvalId: fixture.approvalId, ownerId, epoch: continuationClaim.record.continuationEpoch,
      }),
      runAgent: async (messages, callbacks) => {
        fs.appendFileSync(effectsPath, "provider\n")
        callbacks.onTextChunk("calibre-web is back up")
        messages.push({ role: "assistant", content: "calibre-web is back up" })
        return { outcome: "settled" }
      },
      persist: (messages) => fs.appendFileSync(effectsPath, "persist:" + JSON.stringify(messages) + "\n"),
      deliver: (text) => fs.appendFileSync(effectsPath, "deliver:" + text + "\n"),
    })
    process.stdout.write("DONE\n")
    process.send("closing store")
  } catch (error) {
    process.stderr.write(String(error.stack || error))
    process.exitCode = 1
  } finally {
    store.close()
  }
})
`
}

function createClaimRace(signal: AbortSignal) {
  const cleanup = new AbortController()
  const lifetime = AbortSignal.any([signal, cleanup.signal])
  const workers: { child: ChildProcess, ready: Promise<void>, finished: Promise<void> }[] = []
  let released = false
  return {
    start(owner: string, script: string, ...args: string[]) {
      const child = spawn(process.execPath, ["-e", script, ...args, owner], { stdio: ["ignore", "pipe", "pipe", "ipc"] })
      const ready = Promise.withResolvers<void>()
      child.on("message", step => { if (step === "READY") ready.resolve() })
      child.stderr?.once("data", chunk => cleanup.abort(new Error(`${owner}: ${chunk}`)))
      const finished = waitForApprovalWorker(child, owner, lifetime).then(line => {
        if (!released || line !== "DONE") throw new Error(`${owner} exited without completing the claim race: ${line}`)
      })
      workers.push({ child, ready: ready.promise, finished })
      return child
    },
    async waitForReady() {
      // A claimant can die after READY while its peer is still loading.
      await Promise.race([Promise.all(workers.map(worker => worker.ready)), ...workers.map(worker => worker.finished)])
    },
    async run() {
      released = true
      for (const worker of workers) worker.child.send("GO")
      await Promise.all(workers.map(worker => worker.finished))
    },
    async close() {
      // Phase timings are appended to the error; the default DOMException is read-only.
      cleanup.abort(new Error("Stopping remaining claimants"))
      await Promise.allSettled(workers.map(worker => worker.finished))
    },
  }
}

afterEach(() => {
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})

describe("durable continuation claim", () => {
  it("rejects invalid owners and non-terminal approval states", () => {
    const invalidOwnerFixture = makeStorePair()
    makeSucceeded(invalidOwnerFixture.first)
    expect(() => invalidOwnerFixture.first.claimContinuation({ approvalId: APPROVAL_ID, ownerId: "" })).toThrow(/invalid_continuation_owner/)
    invalidOwnerFixture.first.close()
    invalidOwnerFixture.second.close()

    const proposedFixture = makeStorePair()
    proposedFixture.first.prepare({
      toolCallId: "call_pending",
      toolName: "shell",
      arguments: { command: "true" },
      schemaDigest: "a".repeat(64),
      toolDigest: "b".repeat(64),
      policyDigest: "c".repeat(64),
      policyId: "shell.test.v1",
      sessionKey: "telegram:chat-7",
      sessionPath: "/tmp/disposable/session.json",
      baseSessionRevision: "d".repeat(64),
      checkpointDigest: "e".repeat(64),
      requesterId: "friend-ari",
      transport: "telegram",
      transportUserId: "42",
      transportChatId: "7",
      expiresAt: "2026-08-17T18:30:00.000Z",
      frozenAssistantMessage: {
        role: "assistant",
        content: null,
        tool_calls: [{ id: "call_pending", type: "function", function: { name: "shell", arguments: "{\"command\":\"true\"}" } }],
      },
    })
    expect(() => proposedFixture.first.claimContinuation({ approvalId: APPROVAL_ID, ownerId: "continuation-a" })).toThrow(/continuation_not_eligible/)
    proposedFixture.first.close()
    proposedFixture.second.close()
  })

  it("allows exactly one SQLite CAS winner to enter the provider continuation", () => {
    const fixture = makeStorePair()
    makeSucceeded(fixture.first)
    const provider = vi.fn()

    const first = (fixture.first as any).claimContinuation({ approvalId: APPROVAL_ID, ownerId: "continuation-a" })
    const second = (fixture.second as any).claimContinuation({ approvalId: APPROVAL_ID, ownerId: "continuation-b" })
    if (first.claimed) provider(first)
    if (second.claimed) provider(second)

    expect([first.claimed, second.claimed].filter(Boolean)).toHaveLength(1)
    expect(provider).toHaveBeenCalledTimes(1)
    fixture.first.close()
    fixture.second.close()
  })

  it("persists a consumed continuation claim across process restart and never retries provider work", () => {
    const fixture = makeStorePair()
    makeSucceeded(fixture.first)
    const claimed = (fixture.first as any).claimContinuation({ approvalId: APPROVAL_ID, ownerId: "continuation-a" })
    expect(claimed.claimed).toBe(true)
    fixture.first.close()
    fixture.second.close()

    const restarted = openApprovalStore(fixture.options)
    const duplicate = (restarted as any).claimContinuation({ approvalId: APPROVAL_ID, ownerId: "continuation-after-restart" })
    expect(duplicate.claimed).toBe(false)
    expect(duplicate.record.continuationOwnerId).toBe("continuation-a")
    restarted.close()
  })

  it("fences continuation completion by owner and epoch", () => {
    const fixture = makeStorePair()
    makeSucceeded(fixture.first)
    const claim = (fixture.first as any).claimContinuation({ approvalId: APPROVAL_ID, ownerId: "continuation-a" })
    ;(fixture.first as any).markContinuationMaterialized({
      approvalId: APPROVAL_ID,
      ownerId: "continuation-a",
      epoch: claim.record.continuationEpoch,
    })

    expect(() => (fixture.second as any).completeContinuation({
      approvalId: APPROVAL_ID,
      ownerId: "continuation-b",
      epoch: claim.record.continuationEpoch,
    })).toThrow()
    const completed = (fixture.first as any).completeContinuation({
      approvalId: APPROVAL_ID,
      ownerId: "continuation-a",
      epoch: claim.record.continuationEpoch,
    })
    expect(completed.continuedAt).toBe("2026-08-17T17:30:00.000Z")
    fixture.first.close()
    fixture.second.close()
  })

  it("fails closed and observes invalid continuation phase transitions", () => {
    const fixture = makeStorePair()
    makeSucceeded(fixture.first)
    const claim = fixture.first.claimContinuation({ approvalId: APPROVAL_ID, ownerId: "continuation-a" })
    const phase = { approvalId: APPROVAL_ID, ownerId: "continuation-a", epoch: claim.record.continuationEpoch }

    expect(() => fixture.first.markContinuationAttempted(phase)).toThrow(/continuation_attempted_not_eligible/)
    fixture.first.markContinuationMaterialized(phase)
    expect(() => fixture.first.markContinuationMaterialized(phase)).toThrow(/continuation_materialized_not_eligible/)
    fixture.first.close()
    fixture.second.close()
  })

  it("reclaims only pre-attempt continuation work from a dead process and fences attempted work", () => {
    const fixture = makeStorePair()
    makeSucceeded(fixture.first)
    const dead = fixture.first.claimContinuation({ approvalId: APPROVAL_ID, ownerId: "dead-owner", ownerPid: 999_999_999 })
    fixture.first.markContinuationMaterialized({
      approvalId: APPROVAL_ID,
      ownerId: "dead-owner",
      epoch: dead.record.continuationEpoch,
    })

    const reclaimed = fixture.second.claimContinuation({ approvalId: APPROVAL_ID, ownerId: "recovery-owner" })
    expect(reclaimed).toMatchObject({ claimed: true, record: { continuationState: "materialized", continuationEpoch: 2 } })
    fixture.second.markContinuationAttempted({
      approvalId: APPROVAL_ID,
      ownerId: "recovery-owner",
      epoch: reclaimed.record.continuationEpoch,
    })
    expect(fixture.first.claimContinuation({ approvalId: APPROVAL_ID, ownerId: "after-attempt", ownerPid: 999_999_998 }).claimed).toBe(false)
    fixture.first.close()
    fixture.second.close()
  })

  it("atomically terminalizes a dead-owner attempted continuation as indeterminate without reclaiming it", () => {
    const fixture = makeStorePair()
    makeSucceeded(fixture.first)
    const dead = fixture.first.claimContinuation({ approvalId: APPROVAL_ID, ownerId: "dead-owner", ownerPid: 999_999_999 })
    fixture.first.markContinuationMaterialized({
      approvalId: APPROVAL_ID,
      ownerId: "dead-owner",
      epoch: dead.record.continuationEpoch,
    })
    fixture.first.markContinuationAttempted({
      approvalId: APPROVAL_ID,
      ownerId: "dead-owner",
      epoch: dead.record.continuationEpoch,
    })

    const recovered = fixture.second.claimContinuation({ approvalId: APPROVAL_ID, ownerId: "recovery-owner" })
    expect(recovered).toMatchObject({
      claimed: false,
      interruptedAfterAttempt: true,
      record: { continuationState: "completed", continuationOwnerId: "recovery-owner", continuationEpoch: 2 },
    })
    const duplicate = fixture.first.claimContinuation({ approvalId: APPROVAL_ID, ownerId: "later-owner" })
    expect(duplicate).toMatchObject({ claimed: false, interruptedAfterAttempt: false, record: { continuationState: "completed" } })
    fixture.first.close()
    fixture.second.close()
  })

  it.each(["loading modules", "claim race"])("identifies and reaps a claimant stuck in %s", async (phase) => {
    const controller = new AbortController()
    const timeout = new Error("Timed out")
    const race = createClaimRace(controller.signal)
    const child = race.start("stuck", `
      process.on("message", () => process.send("claim race"))
      process.send("loading modules")
      if (process.argv[1] === "claim race") process.send("READY")
    `, phase)
    child.on("message", step => { if (step === phase) controller.abort(timeout) })
    await expect(race.waitForReady().then(race.run)).rejects.toBe(timeout)
    expect(timeout.message).toContain(`latest observed phase ${phase}`)
    expect(child.signalCode).toBe("SIGKILL")
  })

  it("fails setup if a ready claimant exits while its peer is still loading", async ({ signal }) => {
    const race = createClaimRace(signal)
    const peer = race.start("loading", `process.on("message", () => {})`)
    try {
      race.start("early exit", `process.send("READY"); process.exitCode = 1`)
      await expect(race.waitForReady()).rejects.toThrow(/worker exited 1/)
    } finally {
      await race.close()
    }
    expect(peer.signalCode).toBe("SIGKILL")
  })
})

describe("durable continuation claim across processes", () => {
  let effectsPath: string
  let race: ReturnType<typeof createClaimRace>
  const checkpoint = {
    approvalId: APPROVAL_ID,
    checkpointDigest: "e".repeat(64),
    baseSessionRevision: "d".repeat(64),
    suspendedSessionRevision: "f".repeat(64),
    argumentDigest: "1".repeat(64),
    schemaDigest: "a".repeat(64),
    toolDigest: "b".repeat(64),
    policyDigest: "c".repeat(64),
    preCallDigest: "2".repeat(64),
    preCallMessages: [{ role: "user", content: "restart calibre-web" }],
    frozenAssistantMessage: {
      role: "assistant",
      content: null,
      tool_calls: [{ id: "call_restart", type: "function", function: { name: "shell", arguments: "{\"command\":\"docker restart calibre-web\"}" } }],
    },
  }

  // #3890, Copilot, Dec 2026: loading both TypeScript graphs took 13s under
  // contention. Estimate 30s for setup alone; keep the original 15s for the race.
  beforeEach(async ({ signal }) => {
    race = createClaimRace(signal)
    const fixture = makeStorePair()
    makeSucceeded(fixture.first)
    fixture.first.close()
    fixture.second.close()
    const root = path.dirname(fixture.databasePath)
    const fixturePath = path.join(root, "continuation.json")
    effectsPath = path.join(root, "effects.ndjson")
    fs.writeFileSync(fixturePath, JSON.stringify({ approvalId: APPROVAL_ID, revision: "f".repeat(64), checkpoint }))
    const storePath = path.resolve(__dirname, "../../heart/approval-store.ts")
    const corePath = path.resolve(__dirname, "../../heart/core.ts")
    for (const owner of ["continuation-a", "continuation-b"]) {
      race.start(owner, continuationWorkerScript(), storePath, corePath, fixture.databasePath, fixturePath, effectsPath)
    }
    await race.waitForReady()
  }, 30_000)

  afterEach(() => race.close())

  it("lets one of two real process claimants produce exactly one pair, provider run, persist, and delivery", async () => {
    await race.run()
    const effects = fs.readFileSync(effectsPath, "utf8").trim().split("\n")
    expect(effects.filter((line) => line === "provider")).toHaveLength(1)
    expect(effects.filter((line) => line.startsWith("persist:"))).toHaveLength(2)
    expect(effects.filter((line) => line === "deliver:calibre-web is back up")).toHaveLength(1)
    const persistedLine = effects.filter((line) => line.startsWith("persist:")).at(-1)!
    const persisted = JSON.parse(persistedLine.slice("persist:".length))
    expect(persisted).toEqual([
      ...checkpoint.preCallMessages,
      checkpoint.frozenAssistantMessage,
      { role: "tool", tool_call_id: "call_restart", content: "restarted" },
      { role: "assistant", content: "calibre-web is back up" },
    ])
  }, 15_000)
})
