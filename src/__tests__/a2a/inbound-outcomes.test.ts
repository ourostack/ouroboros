import { afterEach, beforeAll, describe, expect, it, onTestFinished, vi } from "vitest"
import * as fs from "node:fs"
import * as http from "node:http"
import * as path from "node:path"
import { ready, didKeyIdentityFromEd25519, sealEnvelope, wrapInDataPart, type DidKeyIdentity, type Sodium } from "@ouro.bot/friends/a2a-client"
import { FileFriendStore, upsertAgentPeer } from "@ouro.bot/friends"
import { createTmpBundle, type TmpBundleHandle } from "../test-helpers/tmpdir-bundle"
import { startA2AServer, type A2AServerHandle, type A2ATurnRunner, type A2ATurnRunnerInput } from "../../a2a/server"
import { a2aPeerSessionId } from "../../a2a/config"
import { getSenseSessionPath } from "../../heart/session-path"
import { inboundJournalDir, inboundRecordFileName } from "../../heart/session-path"
import { deriveSessionChronology, loadSessionEnvelopeFile, parseSessionEnvelope } from "../../heart/session-events"
import * as sessionTransactions from "../../mind/session-transaction"
import { openChatMessage, sealChatMessage } from "../../a2a/sealed-chat"
import { FileA2ATaskStore } from "../../a2a/task-store"
import * as nervesRuntime from "../../nerves/runtime"
import type { A2AIdentity } from "../../a2a/identity"
import type { A2AJsonRpcResponse, A2ATask } from "../../a2a/types"
import { INBOUND_OUTCOME_RETENTION_MS, openInboundJournal, readInboundOutcome } from "../../senses/inbound-journal"
import * as failureReports from "../../heart/failure-reports"
import * as relationshipAuthorization from "../../repertoire/relationship-authorization"
import * as net from "node:net"
import { createHash } from "node:crypto"

// Every A2A inbound is written down before its turn runs and ends in exactly one recorded outcome: answered,
// a visible failure, or canceled. A process that dies mid-turn leaves it pending, and the next process replays
// an accepted message (one whose sender did not wait) or records why a direct one can't be answered.

let sodium: Sodium
const bundles: TmpBundleHandle[] = []
const closers: Array<() => Promise<void>> = []

beforeAll(async () => {
  sodium = await ready()
})

afterEach(async () => {
  vi.useRealTimers()
  for (const close of closers.splice(0).reverse()) await close()
  for (const bundle of bundles.splice(0)) bundle.cleanup()
})

function bundle(name: string): TmpBundleHandle {
  const created = createTmpBundle({ agentName: name })
  bundles.push(created)
  return created
}

async function start(options: Parameters<typeof startA2AServer>[0]): Promise<A2AServerHandle> {
  const server = await startA2AServer(options)
  const close = server.close
  let stopped: Promise<void> | undefined
  server.close = () => stopped ??= close()
  closers.push(() => server.close())
  return server
}

async function postRpc(server: A2AServerHandle, method: string, params: unknown): Promise<A2AJsonRpcResponse> {
  const response = await fetch(server.endpointUrl, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ jsonrpc: "2.0", id: "rpc-1", method, params }),
  })
  return await response.json() as A2AJsonRpcResponse
}

function textMessage(text: string, extra: Record<string, unknown> = {}) {
  return { message: { role: "ROLE_USER", messageId: `m-${text}`, parts: [{ text }], ...extra } }
}

function taskOf(response: A2AJsonRpcResponse): A2ATask {
  if ("error" in response) throw new Error(response.error.message)
  return response.result as A2ATask
}

function tokenOf(task: A2ATask): string {
  return (task.metadata?.a2a as { accessToken: string }).accessToken
}

function pendingIds(agentRoot: string): string[] {
  return openInboundJournal(agentRoot, "a2a").pending().map((entry) => entry.id)
}

function outcomes(agentRoot: string): Array<{ outcome: string; attempts: number; detail?: string }> {
  const dir = path.join(agentRoot, "state", "senses", "a2a", "inbound-outcomes")
  return fs.readdirSync(dir).map((name) => JSON.parse(fs.readFileSync(path.join(dir, name), "utf-8")) as { outcome: string; attempts: number; detail?: string })
}

/** Leave an accepted message pending in the journal, as a process that died mid-turn would. */
function journalAccepted(agentRoot: string, id: string, extra: Record<string, unknown> = {}): void {
  openInboundJournal(agentRoot, "a2a").record(id, {
    origin: "accepted",
    responseStyle: "legacy",
    taskId: `task-${id}`,
    accessTokenHash: `hash-${id}`,
    contextId: "default",
    inbound: { role: "ROLE_USER", messageId: `m-${id}`, parts: [{ text: id }] },
    peerAgentId: "a2a-peer",
    peerName: "Peer",
    text: id,
    ...extra,
  })
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

/** A turn runner that waits until the test lets it go or its signal aborts. */
function heldTurn(): { runner: A2ATurnRunner; started: Promise<A2ATurnRunnerInput>; release: (response: string) => void } {
  let onStart!: (input: A2ATurnRunnerInput) => void
  const started = new Promise<A2ATurnRunnerInput>((resolve) => { onStart = resolve })
  let release!: (response: string) => void
  const released = new Promise<string>((resolve) => { release = resolve })
  const runner: A2ATurnRunner = async (input) => {
    input.onTurnStart?.()
    onStart(input)
    const response = await new Promise<string>((resolve, reject) => {
      input.signal?.addEventListener("abort", () => reject(input.signal!.reason), { once: true })
      void released.then(resolve)
    })
    return { response }
  }
  return { runner, started, release }
}

describe("A2A inbound outcomes", () => {
  it.each(["direct", "accepted", "disconnected", "busy"])("keeps a prepared answer pending until its own transport confirms it: %s", async (mode) => {
    const tmp = bundle("a2a-active-work")
    let file: string
    let socket: http.ServerResponse
    if (mode === "busy") {
      const lock = vi.spyOn(sessionTransactions, "withSessionTurnLease").mockRejectedValueOnce(new sessionTransactions.SessionTurnBusyError("busy"))
      onTestFinished(() => lock.mockRestore())
    }
    const timing = () => deriveSessionChronology(loadSessionEnvelopeFile(file)!.events)
    const server = await start({
      agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0,
      turnRunner: async ({ peerAgentId, sessionKey, message, inboundId }) => {
        file = getSenseSessionPath(tmp.agentName, a2aPeerSessionId(peerAgentId), "a2a", sessionKey, tmp.agentRoot)
        fs.mkdirSync(path.dirname(file), { recursive: true })
        const events = [
          { role: "user", content: message, provenance: { inbound: { messageId: `a2a:${inboundId}` } } },
          { role: "assistant", content: null, toolCalls: [
            { id: "final", type: "function", function: { name: "settle", arguments: '{"answer":"10:02"}' } },
          ] },
          { role: "tool", toolCallId: "final", content: "(reply prepared; delivery unconfirmed)" },
          { role: "user", content: message, provenance: { inbound: { messageId: "a2a:another-request" } } },
        ]
        fs.writeFileSync(file, JSON.stringify(parseSessionEnvelope({ version: 2, projection: {}, events })))
        expect(timing().unansweredInboundCount).toBe(2)
        if (mode === "disconnected") socket.destroy()
        return { response: "10:02" }
      },
    })
    server.server.once("request", (_req, res) => { socket = res })
    const request = postRpc(server, "SendMessage", {
      ...textMessage("what time is it?"),
      configuration: { returnImmediately: mode === "accepted" },
    })
    if (mode === "disconnected") await expect(request).rejects.toThrow()
    else expect(taskOf(await request).status.state).toBe(mode === "accepted" ? "TASK_STATE_WORKING" : "TASK_STATE_COMPLETED")
    await vi.waitFor(() => expect(outcomes(tmp.agentRoot)[0]?.outcome).toBe(mode === "disconnected" ? "failed" : "answered"))
    await vi.waitFor(() => expect(timing().unansweredInboundCount).toBe(mode === "disconnected" ? 2 : 1))
    openInboundJournal(tmp.agentRoot, "a2a", { now: () => Date.now() + INBOUND_OUTCOME_RETENTION_MS + 1 })
    expect(outcomes(tmp.agentRoot)).toHaveLength(mode === "busy" ? 1 : 0)
    expect(timing().unansweredInboundCount).toBe(mode === "disconnected" ? 2 : 1)
  })

  it("closes a visible failure after an answered retry, and keeps withdrawn messages closed once receipts expire", async () => {
    const tmp = bundle("a2a-asked-again")
    let file = ""
    const timing = () => deriveSessionChronology(loadSessionEnvelopeFile(file)!.events)
    const server = await start({
      agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0,
      turnRunner: async ({ peerAgentId, sessionKey, message, inboundId }) => {
        file = getSenseSessionPath(tmp.agentName, a2aPeerSessionId(peerAgentId), "a2a", sessionKey, tmp.agentRoot)
        fs.mkdirSync(path.dirname(file), { recursive: true })
        const saved = fs.existsSync(file) ? loadSessionEnvelopeFile(file)!.events : [
          { role: "user", content: "an old message with no id" },
          { role: "assistant", content: "answered long ago" },
          { role: "user", content: "never mind", provenance: { inbound: { messageId: "a2a:withdrawn" } } },
        ]
        const events = [...saved,
          { role: "user", content: message, provenance: { inbound: { messageId: `a2a:${inboundId}` } } },
          { role: "assistant", content: message === "first" ? "that failed" : "10:02" },
        ]
        fs.writeFileSync(file, JSON.stringify(parseSessionEnvelope({ version: 2, projection: {}, events })))
        if (message === "first") throw new Error("provider down")
        return { response: "10:02" }
      },
    })
    const journal = openInboundJournal(tmp.agentRoot, "a2a")
    journal.record("withdrawn", {})
    journal.settle("withdrawn", "canceled")

    expect(await postRpc(server, "SendMessage", textMessage("first"))).toHaveProperty("error")
    await vi.waitFor(() => expect(loadSessionEnvelopeFile(file)!.events.some((event) => event.provenance.inbound?.ended)).toBe(true))
    expect(timing().unansweredInboundCount).toBe(1)
    expect(taskOf(await postRpc(server, "SendMessage", textMessage("again"))).status.state).toBe("TASK_STATE_COMPLETED")
    await vi.waitFor(() => expect(outcomes(tmp.agentRoot).some((entry) => "sessionPending" in entry)).toBe(false))
    openInboundJournal(tmp.agentRoot, "a2a", { now: () => Date.now() + INBOUND_OUTCOME_RETENTION_MS + 1 })
    expect(outcomes(tmp.agentRoot)).toHaveLength(0)
    expect(timing().unansweredInboundCount).toBe(0)
  })

  it.each(["disconnected", "accepted", "fetched", "expired-fetched", "expired-fetched-busy", "withdrawn", "withdrawn-busy"])("keeps an unreported failure after an unrelated answer unless its sender fetched or withdrew it: %s", async (mode) => {
    const tmp = bundle(`a2a-unreported-${mode}`)
    let file = ""
    let response: http.ServerResponse
    const timing = () => deriveSessionChronology(loadSessionEnvelopeFile(file)!.events)
    const runner: A2ATurnRunner = async ({ peerAgentId, sessionKey, message, inboundId }) => {
      file = getSenseSessionPath(tmp.agentName, a2aPeerSessionId(peerAgentId), "a2a", sessionKey, tmp.agentRoot)
      fs.mkdirSync(path.dirname(file), { recursive: true })
      const events = [
        ...(fs.existsSync(file) ? loadSessionEnvelopeFile(file)!.events : []),
        { role: "user", content: message, provenance: { inbound: { messageId: `a2a:${inboundId}` } } },
        { role: "assistant", content: "prepared answer" },
      ]
      fs.writeFileSync(file, JSON.stringify(parseSessionEnvelope({ version: 2, projection: {}, events })))
      if (message === "fails") {
        if (mode === "disconnected") response.destroy()
        throw new Error("stand-in provider unavailable")
      }
      return { response: "unrelated answer" }
    }
    let server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: runner })
    server.server.on("request", (_req, res) => { response = res })
    const first = postRpc(server, "SendMessage", {
      ...textMessage("fails"), configuration: { returnImmediately: mode !== "disconnected" },
    })
    if (mode === "disconnected") await expect(first).rejects.toThrow()
    else {
      const task = taskOf(await first)
      expect(task.status.state).toBe("TASK_STATE_WORKING")
      await vi.waitFor(() => expect(outcomes(tmp.agentRoot)[0]?.outcome).toBe("failed"))
      if (mode.startsWith("expired-fetched")) {
        openInboundJournal(tmp.agentRoot, "a2a", { now: () => Date.now() + INBOUND_OUTCOME_RETENTION_MS + 1 })
        expect(outcomes(tmp.agentRoot)).toHaveLength(0)
      }
      if (mode === "fetched" || mode.startsWith("expired-fetched") || mode === "withdrawn-busy") {
        const busy = mode === "expired-fetched-busy"
          ? vi.spyOn(sessionTransactions, "withSessionTurnLease").mockRejectedValueOnce(new sessionTransactions.SessionTurnBusyError("busy"))
          : undefined
        expect(taskOf(await postRpc(server, "GetTask", { id: task.id, accessToken: tokenOf(task) })).status.state).toBe("TASK_STATE_FAILED")
        await vi.waitFor(() => expect(loadSessionEnvelopeFile(file)!.events[0]!.provenance.inbound?.ended).toBe(true))
        busy?.mockRestore()
      }
      if (mode.startsWith("withdrawn")) {
        const busy = mode === "withdrawn-busy"
          ? vi.spyOn(sessionTransactions, "withSessionTurnLease").mockRejectedValueOnce(new sessionTransactions.SessionTurnBusyError("busy"))
          : undefined
        expect(taskOf(await postRpc(server, "CancelTask", { id: task.id, accessToken: tokenOf(task) })).status.state).toBe("TASK_STATE_CANCELED")
        await vi.waitFor(() => expect(loadSessionEnvelopeFile(file)!.events[0]!.provenance.inbound?.withdrawn).toBe(true))
        busy?.mockRestore()
      }
    }
    if (!mode.startsWith("expired-fetched")) await vi.waitFor(() => expect(outcomes(tmp.agentRoot)[0]?.outcome).toBe("failed"))
    expect(timing().unansweredInboundCount).toBe(mode.startsWith("withdrawn") ? 0 : 1)
    await server.close()
    server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: runner })
    expect(taskOf(await postRpc(server, "SendMessage", textMessage("unrelated"))).status.state).toBe("TASK_STATE_COMPLETED")
    const expected = mode === "fetched" || mode.startsWith("expired-fetched") || mode.startsWith("withdrawn") ? 0 : 1
    await vi.waitFor(() => expect(timing().unansweredInboundCount).toBe(expected))
    await vi.waitFor(() => expect(outcomes(tmp.agentRoot).some((entry) => "sessionPending" in entry)).toBe(false))
    await server.close()
    openInboundJournal(tmp.agentRoot, "a2a", { now: () => Date.now() + INBOUND_OUTCOME_RETENTION_MS + 1 })
    expect(outcomes(tmp.agentRoot)).toHaveLength(0)
    expect(timing().unansweredInboundCount).toBe(expected)
  })

  it("removes a withdrawn request without requiring a later answer, across restart and receipt expiry", async () => {
    const tmp = bundle("a2a-withdrawn-active")
    const held = heldTurn()
    let file = ""
    const server = await start({
      agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0,
      turnRunner: async (input) => {
        file = getSenseSessionPath(tmp.agentName, a2aPeerSessionId(input.peerAgentId), "a2a", input.sessionKey, tmp.agentRoot)
        fs.mkdirSync(path.dirname(file), { recursive: true })
        fs.writeFileSync(file, JSON.stringify(parseSessionEnvelope({ version: 2, projection: {}, events: [
          { role: "user", content: input.message, provenance: { inbound: { messageId: `a2a:${input.inboundId}` } } },
        ] })))
        return held.runner(input)
      },
    })
    const task = taskOf(await postRpc(server, "SendMessage", { ...textMessage("withdraw"), configuration: { returnImmediately: true } }))
    await held.started
    expect(deriveSessionChronology(loadSessionEnvelopeFile(file)!.events).unansweredInboundCount).toBe(1)
    expect(taskOf(await postRpc(server, "CancelTask", { id: task.id, accessToken: tokenOf(task) })).status.state).toBe("TASK_STATE_CANCELED")
    await vi.waitFor(() => expect(loadSessionEnvelopeFile(file)!.events[0]!.provenance.inbound?.withdrawn).toBe(true))
    await server.close()
    openInboundJournal(tmp.agentRoot, "a2a", { now: () => Date.now() + INBOUND_OUTCOME_RETENTION_MS + 1 })
    expect(outcomes(tmp.agentRoot)).toHaveLength(0)
    expect(deriveSessionChronology(loadSessionEnvelopeFile(file)!.events).unansweredInboundCount).toBe(0)
  })

  it.each([false, true])("closes a lost reply only after its authorized task read confirms the answer, after expiry: %s", async (expire) => {
    const tmp = bundle("a2a-retrieved-answer")
    const token = "synthetic-task-token"
    const hash = createHash("sha256").update(token).digest("hex")
    new FileA2ATaskStore(tmp.agentRoot).put({
      id: "lost-task", contextId: "default", status: { state: "TASK_STATE_WORKING", timestamp: new Date().toISOString() },
      history: [], metadata: { a2a: { accessTokenHash: hash } },
    }, `a2a-task-token:${hash}`)
    let file = ""
    let response: http.ServerResponse
    const server = await start({
      agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0,
      turnRunner: async ({ peerAgentId, sessionKey, message, inboundId }) => {
        file = getSenseSessionPath(tmp.agentName, a2aPeerSessionId(peerAgentId), "a2a", sessionKey, tmp.agentRoot)
        fs.mkdirSync(path.dirname(file), { recursive: true })
        fs.writeFileSync(file, JSON.stringify(parseSessionEnvelope({ version: 2, projection: {}, events: [
          { role: "user", content: message, provenance: { inbound: { messageId: `a2a:${inboundId}` } } },
          { role: "assistant", content: "the answer" },
        ] })))
        response.destroy()
        return { response: "the answer" }
      },
    })
    server.server.on("request", (_req, res) => { response = res })
    await expect(postRpc(server, "SendMessage", { ...textMessage("lost", { taskId: "lost-task" }), accessToken: token })).rejects.toThrow()
    await vi.waitFor(() => expect(outcomes(tmp.agentRoot)[0]?.outcome).toBe("failed"))
    const timing = () => deriveSessionChronology(loadSessionEnvelopeFile(file)!.events).unansweredInboundCount
    expect(timing()).toBe(1)
    if (expire) openInboundJournal(tmp.agentRoot, "a2a", { now: () => Date.now() + INBOUND_OUTCOME_RETENTION_MS + 1 })
    server.server.once("request", (_req, res) => res.destroy())
    await expect(postRpc(server, "GetTask", { id: "lost-task", accessToken: token })).rejects.toThrow()
    expect(timing()).toBe(1)
    const fetched = taskOf(await postRpc(server, "GetTask", { id: "lost-task", accessToken: token }))
    expect(fetched.status.state).toBe("TASK_STATE_COMPLETED")
    expect(JSON.stringify(fetched.metadata)).not.toMatch(/inboundId|peerAgentId|answerReceipt/)
    await vi.waitFor(() => expect(loadSessionEnvelopeFile(file)!.events[0]!.provenance.inbound?.answered).toBe(true))
    await server.close()
    openInboundJournal(tmp.agentRoot, "a2a", { now: () => Date.now() + INBOUND_OUTCOME_RETENTION_MS + 1 })
    expect(timing()).toBe(0)
  })

  it.each(["{}", '{"version":2,"events":[]}'])("leaves an unreadable or unrelated chat untouched after the reply arrives: %s", async (raw) => {
    const tmp = bundle("a2a-unmatched")
    const nerves = vi.spyOn(nervesRuntime, "emitNervesEvent")
    let file = ""
    try {
      const server = await start({
        agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0,
        turnRunner: async ({ peerAgentId, sessionKey }) => {
          file = getSenseSessionPath(tmp.agentName, a2aPeerSessionId(peerAgentId), "a2a", sessionKey, tmp.agentRoot)
          fs.mkdirSync(path.dirname(file), { recursive: true })
          fs.writeFileSync(file, raw)
          return { response: "10:02" }
        },
      })
      expect(taskOf(await postRpc(server, "SendMessage", textMessage("when?"))).status.state).toBe("TASK_STATE_COMPLETED")
      await vi.waitFor(() => expect(nerves).toHaveBeenCalledWith(expect.objectContaining({ event: "channel.a2a_answer_record_error" })))
      expect(outcomes(tmp.agentRoot)[0]?.outcome).toBe("answered")
      expect(fs.readFileSync(file, "utf8")).toBe(raw)
    } finally {
      nerves.mockRestore()
    }
  })

  it.each(["failed", "canceled"] as const)("does not keep a receipt pinned when a %s turn saved no matching message", async (outcome) => {
    const tmp = bundle("a2a-unmatched-outcome")
    const held = heldTurn()
    let file = ""
    let bytes = ""
    const server = await start({
      agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0,
      turnRunner: async (input) => {
        file = getSenseSessionPath(tmp.agentName, a2aPeerSessionId(input.peerAgentId), "a2a", input.sessionKey, tmp.agentRoot)
        fs.mkdirSync(path.dirname(file), { recursive: true })
        bytes = JSON.stringify(parseSessionEnvelope({ version: 2, projection: {}, events: [
          { role: "user", content: "someone else is still waiting", provenance: { inbound: { messageId: "a2a:other" } } },
        ] }))
        fs.writeFileSync(file, bytes)
        if (outcome === "failed") throw new Error("synthetic provider failed before saving the inbound")
        return held.runner(input)
      },
    })
    const task = taskOf(await postRpc(server, "SendMessage", { ...textMessage("no saved inbound"), configuration: { returnImmediately: true } }))
    if (outcome === "canceled") {
      await held.started
      expect(taskOf(await postRpc(server, "CancelTask", { id: task.id, accessToken: tokenOf(task) })).status.state).toBe("TASK_STATE_CANCELED")
    }
    await vi.waitFor(() => expect(outcomes(tmp.agentRoot)[0]?.outcome).toBe(outcome))
    if (outcome === "failed") {
      expect(taskOf(await postRpc(server, "GetTask", { id: task.id, accessToken: tokenOf(task) })).status.state).toBe("TASK_STATE_FAILED")
    }
    await vi.waitFor(() => expect(outcomes(tmp.agentRoot)[0]).not.toHaveProperty("sessionPending"))
    await server.close()
    openInboundJournal(tmp.agentRoot, "a2a", { now: () => Date.now() + INBOUND_OUTCOME_RETENTION_MS + 1 })
    expect(outcomes(tmp.agentRoot)).toHaveLength(0)
    expect(fs.readFileSync(file, "utf8")).toBe(bytes)
    expect(deriveSessionChronology(loadSessionEnvelopeFile(file)!.events).unansweredInboundCount).toBe(1)
  })

  it.each([
    null, "not a receipt", [],
    { id: 1 }, { sense: "telegram" }, { outcome: "canceled" },
    { receivedAt: null }, { settledAt: null }, { attempts: "one" },
  ])("does not recreate an expired outcome from malformed task metadata: %j", async (invalid) => {
    const tmp = bundle("a2a-invalid-task-receipt")
    const token = "synthetic-receipt-token"
    const hash = createHash("sha256").update(token).digest("hex")
    const receipt = {
      id: "failed", sense: "a2a", outcome: "failed", receivedAt: new Date().toISOString(),
      settledAt: new Date().toISOString(), attempts: 1,
    }
    const failureReceipt = invalid && typeof invalid === "object" && !Array.isArray(invalid) ? { ...receipt, ...invalid } : invalid
    new FileA2ATaskStore(tmp.agentRoot).put({
      id: "failed-task", contextId: "default", status: { state: "TASK_STATE_FAILED", timestamp: new Date().toISOString() },
      history: [], metadata: { a2a: { accessTokenHash: hash, inboundId: "failed", peerAgentId: "peer", failureReceipt } },
    }, `a2a-task-token:${hash}`)
    const file = getSenseSessionPath(tmp.agentName, a2aPeerSessionId("peer"), "a2a", "default", tmp.agentRoot)
    fs.mkdirSync(path.dirname(file), { recursive: true })
    const bytes = JSON.stringify(parseSessionEnvelope({ version: 2, projection: {}, events: [
      { role: "user", content: "another sender is still waiting", provenance: { inbound: { messageId: "a2a:other" } } },
    ] }))
    fs.writeFileSync(file, bytes)
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async () => { throw new Error("must not replay") } })
    const fetched = taskOf(await postRpc(server, "GetTask", { id: "failed-task", accessToken: token }))
    expect(fetched.status.state).toBe("TASK_STATE_FAILED")
    expect(fetched.metadata?.a2a).not.toHaveProperty("failureReceipt")
    await server.close()
    expect(readInboundOutcome(tmp.agentRoot, "a2a", "failed")).toBeNull()
    expect(pendingIds(tmp.agentRoot)).toEqual([])
    expect(fs.readFileSync(file, "utf8")).toBe(bytes)
    expect(deriveSessionChronology(loadSessionEnvelopeFile(file)!.events).unansweredInboundCount).toBe(1)
  })

  it("leaves an unrelated waiting chat untouched if the transport receipt disappears before its session lease", async () => {
    const tmp = bundle("a2a-missing-leased-receipt")
    let inboundId = ""
    let file = ""
    let bytes = ""
    const read = sessionTransactions.readSessionTransaction
    const transaction = vi.spyOn(sessionTransactions, "readSessionTransaction").mockImplementationOnce((sessionPath, lease) => {
      fs.rmSync(path.join(inboundJournalDir(tmp.agentRoot, "a2a"), "inbound-outcomes", inboundRecordFileName(inboundId)), { force: true })
      return read(sessionPath, lease)
    })
    const nerves = vi.spyOn(nervesRuntime, "emitNervesEvent")
    try {
      const server = await start({
        agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0,
        turnRunner: async (input) => {
          inboundId = input.inboundId
          file = getSenseSessionPath(tmp.agentName, a2aPeerSessionId(input.peerAgentId), "a2a", input.sessionKey, tmp.agentRoot)
          fs.mkdirSync(path.dirname(file), { recursive: true })
          bytes = JSON.stringify(parseSessionEnvelope({ version: 2, projection: {}, events: [
            { role: "user", content: "unrelated waiting request", provenance: { inbound: { messageId: "a2a:other" } } },
          ] }))
          fs.writeFileSync(file, bytes)
          return { response: "delivered answer" }
        },
      })
      expect(taskOf(await postRpc(server, "SendMessage", textMessage("receipt lost"))).status.state).toBe("TASK_STATE_COMPLETED")
      await vi.waitFor(() => expect(nerves).toHaveBeenCalledWith(expect.objectContaining({ event: "channel.a2a_answer_record_error" })))
      expect(fs.readFileSync(file, "utf8")).toBe(bytes)
      expect(deriveSessionChronology(loadSessionEnvelopeFile(file)!.events).unansweredInboundCount).toBe(1)
      expect(readInboundOutcome(tmp.agentRoot, "a2a", inboundId)).toBeNull()
    } finally {
      transaction.mockRestore()
      nerves.mockRestore()
    }
  })

  it("preserves another writer's confirmed outcome when the turn finishes after it", async () => {
    const tmp = bundle("a2a-outcome-already-confirmed")
    let inboundId = ""
    const server = await start({
      agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0,
      turnRunner: async (input) => {
        inboundId = input.inboundId
        expect(openInboundJournal(tmp.agentRoot, "a2a").settle(inboundId, "answered", "confirmed by another writer")).toBe(true)
        return { response: "already delivered" }
      },
    })
    const task = taskOf(await postRpc(server, "SendMessage", textMessage("already answered")))
    expect(task.status.state).toBe("TASK_STATE_COMPLETED")
    expect(task.metadata?.a2a).not.toHaveProperty("answerReceipt")
    await server.close()
    expect(readInboundOutcome(tmp.agentRoot, "a2a", inboundId)).toMatchObject({ outcome: "answered", detail: "confirmed by another writer" })
    expect(pendingIds(tmp.agentRoot)).toEqual([])
  })

  it.each(["running", "startup"] as const)("preserves a withdrawal recorded by another writer during %s", async (mode) => {
    const tmp = bundle("a2a-concurrent-withdrawal")
    const journal = openInboundJournal(tmp.agentRoot, "a2a")
    const held = heldTurn()
    const canceledTask: A2ATask = { id: "task-withdrawn", contextId: "default", status: { state: "TASK_STATE_CANCELED", timestamp: new Date().toISOString() }, history: [] }
    const runner = vi.fn<A2ATurnRunner>(async (input) => {
      input.signal?.addEventListener("abort", () => journal.settle(input.inboundId, "canceled", "withdrawn by another writer"), { once: true })
      return held.runner(input)
    })
    if (mode === "startup") {
      journalAccepted(tmp.agentRoot, "withdrawn")
      new FileA2ATaskStore(tmp.agentRoot).put(canceledTask, "a2a-task-token:hash-withdrawn")
    }
    const get = mode === "startup"
      ? vi.spyOn(FileA2ATaskStore.prototype, "get").mockImplementationOnce(() => {
        expect(journal.settle("withdrawn", "canceled", "withdrawn by another writer")).toBe(true)
        return canceledTask
      })
      : undefined
    try {
      const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: runner })
      if (mode === "running") {
        const task = taskOf(await postRpc(server, "SendMessage", { ...textMessage("withdraw during turn"), configuration: { returnImmediately: true } }))
        await held.started
        expect(taskOf(await postRpc(server, "CancelTask", { id: task.id, accessToken: tokenOf(task) })).status.state).toBe("TASK_STATE_CANCELED")
      } else {
        await server.replayed
        expect(runner).not.toHaveBeenCalled()
      }
      await server.close()
      expect(outcomes(tmp.agentRoot)).toEqual([expect.objectContaining({ outcome: "canceled", detail: "withdrawn by another writer" })])
      expect(pendingIds(tmp.agentRoot)).toEqual([])
    } finally {
      get?.mockRestore()
    }
  })

  it("records a message before its turn runs and settles it as answered", async () => {
    const tmp = bundle("a2a-outcome-answered")
    let pendingDuringTurn: string[] = []
    const server = await start({
      agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0,
      turnRunner: async () => {
        pendingDuringTurn = pendingIds(tmp.agentRoot)
        return { response: "hi back" }
      },
    })

    const task = taskOf(await postRpc(server, "SendMessage", textMessage("hello")))
    expect(task.status.state).toBe("TASK_STATE_COMPLETED")
    expect(pendingDuringTurn).toHaveLength(1)
    expect(pendingIds(tmp.agentRoot)).toEqual([])
    expect(readInboundOutcome(tmp.agentRoot, "a2a", pendingDuringTurn[0]!)).toMatchObject({ outcome: "answered", attempts: 1 })
  })

  it("ends a turn that throws as a FAILED task carrying the error, not one left WORKING", async () => {
    const tmp = bundle("a2a-outcome-failed")
    const server = await start({
      agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0,
      turnRunner: async () => { throw new Error("provider down") },
    })

    const rpc = await postRpc(server, "SendMessage", textMessage("hello"))
    if (!("error" in rpc)) throw new Error("expected an error")
    expect(rpc.error.message).toBe("provider down")
    const data = rpc.error.data as { taskId: string; accessToken: string; state: string }
    expect(data.state).toBe("TASK_STATE_FAILED")

    const fetched = taskOf(await postRpc(server, "GetTask", { id: data.taskId, accessToken: data.accessToken }))
    expect(fetched.status.state).toBe("TASK_STATE_FAILED")
    expect(fetched.status.message?.parts[0]?.text).toContain("provider down")
    expect(pendingIds(tmp.agentRoot)).toEqual([])
  })

  it("stops a turn that runs past its deadline and records it as failed", async () => {
    const tmp = bundle("a2a-outcome-deadline")
    const held = heldTurn()
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: held.runner, turnTimeoutMs: 50 })

    const rpc = await postRpc(server, "SendMessage", textMessage("slow"))
    if (!("error" in rpc)) throw new Error("expected an error")
    expect(rpc.error.message).toContain("stopped after")
    expect((rpc.error.data as { state: string }).state).toBe("TASK_STATE_FAILED")
    expect((await held.started).signal?.aborted).toBe(true)
    expect(pendingIds(tmp.agentRoot)).toEqual([])
  })

  it.each(["before the turn", "as the turn returns"])("does not mark the reply answered when the socket closes %s", async (when) => {
    const tmp = bundle("a2a-lost-reply")
    let response: http.ServerResponse
    const runner = vi.fn(async () => {
      response.destroy()
      return { response: "not sent" }
    })
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: runner })
    server.server.once("request", (req, res) => {
      response = res
      if (when === "before the turn") req.once("end", () => res.destroy())
    })
    await expect(postRpc(server, "SendMessage", textMessage("work"))).rejects.toThrow()
    await vi.waitFor(() => expect(outcomes(tmp.agentRoot)).toEqual([
      expect.objectContaining({ outcome: "failed", detail: expect.stringContaining("disconnected") }),
    ]))
    expect(runner).toHaveBeenCalledTimes(1)
  })

  it("lets CancelTask stop the running turn, and the turn's end does not overwrite CANCELED", async () => {
    const tmp = bundle("a2a-outcome-cancel")
    let runner: A2ATurnRunner = async () => ({ response: "first answer" })
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: (input) => runner(input) })

    // An open task (one waiting for more input) the sender continues.
    const first = taskOf(await postRpc(server, "SendMessage", textMessage("start")))
    const token = tokenOf(first)
    const taskDir = path.join(tmp.agentRoot, "state", "a2a", "tasks")
    const [taskFile] = fs.readdirSync(taskDir).map((name) => path.join(taskDir, name))
    const stored = JSON.parse(fs.readFileSync(taskFile!, "utf-8")) as A2ATask
    fs.writeFileSync(taskFile!, JSON.stringify({ ...stored, status: { ...stored.status, state: "TASK_STATE_INPUT_REQUIRED" } }))

    const held = heldTurn()
    runner = held.runner
    const continued = postRpc(server, "SendMessage", { accessToken: token, ...(textMessage("more", { taskId: first.id }) as object) })
    const input = await held.started

    const canceled = taskOf(await postRpc(server, "CancelTask", { id: first.id, accessToken: token }))
    expect(canceled.status.state).toBe("TASK_STATE_CANCELED")
    expect(input.signal?.aborted).toBe(true)

    const reply = taskOf(await continued)
    expect(reply.status.state).toBe("TASK_STATE_CANCELED")
    const fetched = taskOf(await postRpc(server, "GetTask", { id: first.id, accessToken: token }))
    expect(fetched.status.state).toBe("TASK_STATE_CANCELED")
    expect(pendingIds(tmp.agentRoot)).toEqual([])
  })

  it("keeps a canceled task CANCELED even when its turn ignores the cancel and answers", async () => {
    const tmp = bundle("a2a-outcome-cancel-ignored")
    let release!: () => void
    const released = new Promise<void>((resolve) => { release = resolve })
    let onStart!: () => void
    const started = new Promise<void>((resolve) => { onStart = resolve })
    let runner: A2ATurnRunner = async () => ({ response: "first answer" })
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: (input) => runner(input) })
    const first = taskOf(await postRpc(server, "SendMessage", textMessage("start")))
    const token = tokenOf(first)
    const taskDir = path.join(tmp.agentRoot, "state", "a2a", "tasks")
    const [taskFile] = fs.readdirSync(taskDir).map((name) => path.join(taskDir, name))
    const stored = JSON.parse(fs.readFileSync(taskFile!, "utf-8")) as A2ATask
    fs.writeFileSync(taskFile!, JSON.stringify({ ...stored, status: { ...stored.status, state: "TASK_STATE_INPUT_REQUIRED" } }))

    runner = async () => { onStart(); await released; return { response: "answered anyway" } }
    const continued = postRpc(server, "SendMessage", { accessToken: token, ...(textMessage("more", { taskId: first.id }) as object) })
    await started
    await postRpc(server, "CancelTask", { id: first.id, accessToken: token })
    release()
    expect(taskOf(await continued).status.state).toBe("TASK_STATE_CANCELED")
    expect(taskOf(await postRpc(server, "GetTask", { id: first.id, accessToken: token })).status.state).toBe("TASK_STATE_CANCELED")
  })

  it("answers an in-flight direct message with a failure on shutdown instead of leaving it hanging", async () => {
    const tmp = bundle("a2a-outcome-shutdown")
    const held = heldTurn()
    const server = await startA2AServer({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: held.runner })
    const sent = postRpc(server, "SendMessage", textMessage("hello"))
    await held.started
    const [inboundId] = pendingIds(tmp.agentRoot)

    await server.close()
    const rpc = await sent
    if (!("error" in rpc)) throw new Error("expected an error")
    expect(rpc.error.message).toContain("stopped before answering")
    expect(pendingIds(tmp.agentRoot)).toEqual([])
    expect(readInboundOutcome(tmp.agentRoot, "a2a", inboundId!)).toMatchObject({ outcome: "failed" })
  })

  it("answers with a JSON-RPC error when the task store cannot be written", async () => {
    const tmp = bundle("a2a-outcome-store-error")
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async () => ({ response: "unused" }) })
    const put = vi.spyOn(FileA2ATaskStore.prototype, "put").mockImplementation(() => { throw new Error("disk full") })
    try {
      const rpc = await postRpc(server, "SendMessage", textMessage("hello"))
      expect("error" in rpc ? rpc.error : null).toMatchObject({ code: -32000, message: "disk full" })
    } finally {
      put.mockRestore()
    }
    // The journal still records the failure, so nothing is left pending for the life of the process.
    expect(pendingIds(tmp.agentRoot)).toEqual([])
    expect(outcomes(tmp.agentRoot)).toEqual([expect.objectContaining({ outcome: "failed", detail: "disk full" })])
  })

  it("answers with a JSON-RPC error when a request fails outside any turn", async () => {
    const tmp = bundle("a2a-outcome-request-error")
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async () => ({ response: "unused" }) })
    const get = vi.spyOn(FileA2ATaskStore.prototype, "get").mockImplementation(() => { throw new Error("disk gone") })
    try {
      const rpc = await postRpc(server, "GetTask", { id: "task-1", accessToken: "token-1" })
      expect("error" in rpc ? rpc.error : null).toMatchObject({ code: -32000, message: "disk gone" })
    } finally {
      get.mockRestore()
    }
  })

  it("records a turn whose answer cannot be stored as a visible failure", async () => {
    const tmp = bundle("a2a-outcome-answer-store-error")
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async () => ({ response: "lost" }) })
    const realPut = FileA2ATaskStore.prototype.put
    const put = vi.spyOn(FileA2ATaskStore.prototype, "put").mockImplementation(function (this: FileA2ATaskStore, task, scope) {
      if (task.status.state === "TASK_STATE_COMPLETED") throw new Error("disk full")
      realPut.call(this, task, scope)
    })
    let rpc: A2AJsonRpcResponse
    try {
      rpc = await postRpc(server, "SendMessage", textMessage("hello"))
    } finally {
      put.mockRestore()
    }
    if (!("error" in rpc)) throw new Error("expected an error")
    const data = rpc.error.data as { taskId: string; accessToken: string; state: string }
    expect(data.state).toBe("TASK_STATE_FAILED")
    expect(taskOf(await postRpc(server, "GetTask", { id: data.taskId, accessToken: data.accessToken })).status.state).toBe("TASK_STATE_FAILED")
    expect(outcomes(tmp.agentRoot)).toEqual([expect.objectContaining({ outcome: "failed", detail: "disk full" })])
  })

  it("records a pending direct message as failed even when its FAILED task cannot be written", async () => {
    const tmp = bundle("a2a-outcome-replay-store-error")
    journalAccepted(tmp.agentRoot, "abandoned", { origin: "direct" })

    const put = vi.spyOn(FileA2ATaskStore.prototype, "put").mockImplementation(() => { throw new Error("disk full") })
    try {
      const next = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async () => ({ response: "unused" }) })
      await next.replayed
    } finally {
      put.mockRestore()
    }
    expect(pendingIds(tmp.agentRoot)).toEqual([])
    expect(outcomes(tmp.agentRoot)).toEqual([expect.objectContaining({ outcome: "failed", detail: expect.stringContaining("stopped before answering") })])
  })

  it("keeps replaying the other pending messages when one of them throws, and counts the attempt", async () => {
    const tmp = bundle("a2a-outcome-replay-isolated")
    journalAccepted(tmp.agentRoot, "first")
    journalAccepted(tmp.agentRoot, "second")
    const get = vi.spyOn(FileA2ATaskStore.prototype, "get").mockImplementationOnce(() => { throw new Error("corrupt task file") })
    const nerves = vi.spyOn(nervesRuntime, "emitNervesEvent")
    const turns: string[] = []
    try {
      const next = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async (input) => { turns.push(input.message); return { response: "ok" } } })
      await next.replayed
      expect(nerves.mock.calls.map(([event]) => event.event)).toContain("channel.a2a_inbound_replay_error")
    } finally {
      get.mockRestore()
      nerves.mockRestore()
    }
    expect(turns).toEqual(["second"])
    expect(readInboundOutcome(tmp.agentRoot, "a2a", "second")).toMatchObject({ outcome: "answered" })
    // The one that threw stays pending with the attempt counted, so it cannot block every start for good.
    expect(openInboundJournal(tmp.agentRoot, "a2a").pending()).toEqual([expect.objectContaining({ id: "first", attempts: 1 })])
  })

  it("runs a pending message an older version journaled from its relay inbox, and one that used its attempts is failed", async () => {
    const tmp = bundle("a2a-outcome-old-relay-entry")
    journalAccepted(tmp.agentRoot, "from-the-relay", { origin: "relay" })
    journalAccepted(tmp.agentRoot, "tried-out", { origin: "relay" })
    for (let attempt = 0; attempt < 3; attempt += 1) openInboundJournal(tmp.agentRoot, "a2a").beginAttempt("tried-out")
    const turns: string[] = []
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async (input) => { turns.push(input.message); return { response: "ok" } } })
    await server.replayed
    expect(turns).toEqual(["from-the-relay"])
    expect(readInboundOutcome(tmp.agentRoot, "a2a", "from-the-relay")).toMatchObject({ outcome: "answered" })
    expect(readInboundOutcome(tmp.agentRoot, "a2a", "tried-out")).toMatchObject({ outcome: "failed", detail: expect.stringContaining("3 attempts") })
    expect(pendingIds(tmp.agentRoot)).toEqual([])
  })

  it("does not run a pending message again when its journal says only that part of the reply went out", async () => {
    const tmp = bundle("a2a-outcome-spoke-legacy")
    journalAccepted(tmp.agentRoot, "spoke-without-records")
    openInboundJournal(tmp.agentRoot, "a2a").markSpoke("spoke-without-records")
    const turns: A2ATurnRunnerInput[] = []
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async (input) => { turns.push(input); return { response: "again" } } })
    await server.replayed
    expect(turns).toEqual([])
    expect(readInboundOutcome(tmp.agentRoot, "a2a", "spoke-without-records")).toMatchObject({ outcome: "failed", detail: expect.stringContaining("after a message went out") })
  })

  it("does not run a delegated command again after a restart, and records why", async () => {
    const tmp = bundle("a2a-outcome-replay-delegated")
    journalAccepted(tmp.agentRoot, "delegated", { verifiedChat: { did: "did:key:z6Mkpeer", friendId: "friend-1", onBehalfOf: "principal", issuedAt: "2026-11-22T00:00:00.000Z" } })
    const turns: A2ATurnRunnerInput[] = []
    const next = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async (input) => { turns.push(input); return { response: "unused" } } })
    await next.replayed
    expect(turns).toEqual([])
    expect(readInboundOutcome(tmp.agentRoot, "a2a", "delegated")).toMatchObject({ outcome: "failed", detail: expect.stringContaining("delegated command") })
  })

  it.each([
    ["TASK_STATE_COMPLETED", "answered"],
    ["TASK_STATE_CANCELED", "canceled"],
  ])("settles a pending message whose task already reached %s instead of running it again", async (state, outcome) => {
    const tmp = bundle(`a2a-outcome-replay-${outcome}`)
    journalAccepted(tmp.agentRoot, "finished")
    const file = getSenseSessionPath(tmp.agentName, a2aPeerSessionId("a2a-peer"), "a2a", "default", tmp.agentRoot)
    fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.writeFileSync(file, JSON.stringify(parseSessionEnvelope({ version: 2, projection: {}, events: [
      { role: "user", content: "finished", provenance: { inbound: { messageId: "a2a:finished" } } },
      ...(outcome === "answered" ? [{ role: "assistant", content: "answered" }] : []),
    ] })))
    new FileA2ATaskStore(tmp.agentRoot).put({ id: "task-finished", contextId: "default", status: { state: state as A2ATask["status"]["state"], timestamp: new Date().toISOString() }, history: [] }, "a2a-task-token:hash-finished")
    const turns: A2ATurnRunnerInput[] = []
    const next = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async (input) => { turns.push(input); return { response: "again" } } })
    await next.replayed
    expect(turns).toEqual([])
    expect(readInboundOutcome(tmp.agentRoot, "a2a", "finished")).toMatchObject({ outcome })
    await next.close()
    openInboundJournal(tmp.agentRoot, "a2a", { now: () => Date.now() + INBOUND_OUTCOME_RETENTION_MS + 1 })
    expect(outcomes(tmp.agentRoot)).toHaveLength(0)
    expect(deriveSessionChronology(loadSessionEnvelopeFile(file)!.events).unansweredInboundCount).toBe(0)
  })

  it("stops replaying when the server shuts down, and spends no attempt on what it did not finish", async () => {
    const tmp = bundle("a2a-outcome-replay-shutdown")
    journalAccepted(tmp.agentRoot, "first")
    journalAccepted(tmp.agentRoot, "second")
    const held = heldTurn()
    const server = await startA2AServer({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: held.runner })
    expect((await held.started).message).toBe("first")
    await server.close()
    await server.replayed
    expect(openInboundJournal(tmp.agentRoot, "a2a").pending().map((entry) => [entry.id, entry.attempts])).toEqual([["first", 0], ["second", 0]])
  })

  it("skips a left-over message that was settled while the replay worked through the ones before it", async () => {
    const tmp = bundle("a2a-outcome-replay-settled-meanwhile")
    journalAccepted(tmp.agentRoot, "first")
    journalAccepted(tmp.agentRoot, "second")
    const held = heldTurn()
    const turns: string[] = []
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async (input) => { turns.push(input.message); return held.runner(input) } })
    await held.started
    openInboundJournal(tmp.agentRoot, "a2a").settle("second", "canceled")
    held.release("done")
    await server.replayed
    expect(turns).toEqual(["first"])
    expect(readInboundOutcome(tmp.agentRoot, "a2a", "second")).toMatchObject({ outcome: "canceled" })
  })

  it("does not take a message that arrives while the server is starting for one an earlier process left", async () => {
    const tmp = bundle("a2a-outcome-startup-window")
    const port = await new Promise<number>((resolve) => {
      const probe = net.createServer().listen(0, "127.0.0.1", () => {
        const { port: free } = probe.address() as net.AddressInfo
        probe.close(() => resolve(free))
      })
    })
    // Startup waits on its failure reports after it starts listening; a message can arrive in that time.
    let releaseStartup!: () => void
    const startupGate = new Promise<void>((resolve) => { releaseStartup = resolve })
    const reports = vi.spyOn(failureReports, "dispatchPendingFailureReports").mockImplementation(async () => { await startupGate; return undefined as never })
    const held = heldTurn()
    try {
      const starting = startA2AServer({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, host: "127.0.0.1", port, turnRunner: held.runner })
      const sent = (async () => {
        const response = await fetch(`http://127.0.0.1:${port}/a2a`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ jsonrpc: "2.0", id: "rpc-1", method: "SendMessage", params: textMessage("early") }) })
        return await response.json() as A2AJsonRpcResponse
      })()
      await held.started
      releaseStartup()
      const server = await starting
      closers.push(() => server.close())
      await server.replayed
      held.release("on time")
      expect(taskOf(await sent).status.state).toBe("TASK_STATE_COMPLETED")
    } finally {
      reports.mockRestore()
    }
    expect(outcomes(tmp.agentRoot)).toEqual([expect.objectContaining({ outcome: "answered" })])
  })

  it("does not start a new deadline for a turn that reports its start after it was stopped", async () => {
    const tmp = bundle("a2a-outcome-late-start")
    let lateStart: Promise<void> | undefined
    const server = await start({
      agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnTimeoutMs: 50,
      turnRunner: (input) => new Promise((_resolve, reject) => {
        input.signal?.addEventListener("abort", () => {
          lateStart = sleep(20).then(() => input.onTurnStart?.())
          reject(input.signal!.reason)
        }, { once: true })
      }),
    })
    const rpc = await postRpc(server, "SendMessage", textMessage("late"))
    expect("error" in rpc).toBe(true)
    await lateStart
    expect(outcomes(tmp.agentRoot)).toEqual([expect.objectContaining({ outcome: "failed" })])
  })

  it("does not count time spent waiting for the turn ahead against the turn's own deadline", async () => {
    const tmp = bundle("a2a-outcome-deadline-queue")
    const deadline = 1_000
    let arrive!: (input: A2ATurnRunnerInput) => void
    const arrived = new Promise<A2ATurnRunnerInput>((resolve) => { arrive = resolve })
    let answer!: (output: { response: string }) => void
    const answered = new Promise<{ response: string }>((resolve) => { answer = resolve })
    const server = await start({
      agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnTimeoutMs: deadline,
      turnRunner: (input) => { arrive(input); return answered },
    })
    // The server starts the deadline before it writes the task, so on a real clock a slow disk could use up the wait.
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] })
    const sent = postRpc(server, "SendMessage", textMessage("queued"))
    const turn = await arrived
    vi.advanceTimersByTime(deadline - 1)
    expect(turn.signal?.aborted).toBe(false)
    turn.onTurnStart?.()
    vi.advanceTimersByTime(deadline - 1)
    expect(turn.signal?.aborted).toBe(false)
    answer({ response: "made it" })
    expect(taskOf(await sent).status.state).toBe("TASK_STATE_COMPLETED")
  })

  it("records a turn that never got its place in the queue as failed once it has waited a full deadline", async () => {
    const tmp = bundle("a2a-outcome-deadline-never-started")
    const server = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnTimeoutMs: 50, turnRunner: () => new Promise(() => undefined) })
    const rpc = await postRpc(server, "SendMessage", textMessage("stuck in line"))
    if (!("error" in rpc)) throw new Error("expected an error")
    expect(rpc.error.message).toContain("waiting for the turn ahead")
    expect(outcomes(tmp.agentRoot)).toEqual([expect.objectContaining({ outcome: "failed" })])
  })

  it("records a direct message whose process died mid-turn as failed at the next start", async () => {
    const tmp = bundle("a2a-outcome-crash-direct")
    // A crash, unlike closing a socket, leaves no running server to observe the disconnect.
    const inboundId = "interrupted"
    journalAccepted(tmp.agentRoot, inboundId, { origin: "direct" })
    openInboundJournal(tmp.agentRoot, "a2a").beginAttempt(inboundId)

    const turns: A2ATurnRunnerInput[] = []
    const next = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async (input) => { turns.push(input); return { response: "late" } } })
    await next.replayed
    // The sender saw the connection drop and has no way to receive a late answer, so it is not run again.
    expect(turns).toEqual([])
    expect(readInboundOutcome(tmp.agentRoot, "a2a", inboundId!)).toMatchObject({ outcome: "failed", detail: expect.stringContaining("stopped before answering") })
    const taskDir = path.join(tmp.agentRoot, "state", "a2a", "tasks")
    const states = fs.readdirSync(taskDir).map((name) => (JSON.parse(fs.readFileSync(path.join(taskDir, name), "utf-8")) as A2ATask).status.state)
    expect(states).toEqual(["TASK_STATE_FAILED"])
  })

  it("does not infer a direct delivery from a saved answer after a crash", async () => {
    const tmp = bundle("a2a-crash-before-write")
    journalAccepted(tmp.agentRoot, "saved", { origin: "direct" })
    const store = new FileA2ATaskStore(tmp.agentRoot)
    store.put({ id: "task-saved", contextId: "default", status: { state: "TASK_STATE_COMPLETED", timestamp: new Date().toISOString() }, history: [] }, "a2a-task-token:hash-saved")
    const runner = vi.fn(async () => ({ response: "again" }))
    const next = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: runner })
    await next.replayed
    expect(runner).not.toHaveBeenCalled()
    expect(readInboundOutcome(tmp.agentRoot, "a2a", "saved")).toMatchObject({ outcome: "failed" })
    expect(store.get("task-saved", "a2a-task-token:hash-saved")?.status.state).toBe("TASK_STATE_COMPLETED")
  })

  it("does not overwrite a recovered outcome when the old connection finally closes", async () => {
    const tmp = bundle("a2a-recovered-disconnect")
    const held = heldTurn()
    const old = await startA2AServer({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: held.runner })
    const sent = postRpc(old, "SendMessage", textMessage("work"))
    await held.started
    const [id] = pendingIds(tmp.agentRoot)
    const next = await start({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, turnRunner: async () => ({ response: "unexpected" }) })
    await next.replayed
    const recovered = readInboundOutcome(tmp.agentRoot, "a2a", id!)
    expect(recovered?.outcome).toBe("failed")
    old.server.closeAllConnections()
    await expect(sent).rejects.toThrow()
    held.release("too late")
    await old.close()
    expect(outcomes(tmp.agentRoot)).toEqual([recovered])
  })
})

describe("A2A accepted inbound outcomes", () => {
  function seededIdentity(): A2AIdentity & DidKeyIdentity {
    const seedBytes = sodium.randombytes_buf(32)
    const kp = sodium.crypto_sign_seed_keypair(seedBytes)
    return { ...didKeyIdentityFromEd25519({ sodium, ed25519Pub: kp.publicKey, ed25519Priv: kp.privateKey }), seed: Buffer.from(seedBytes).toString("base64url") }
  }

  async function acceptingPeer(name: string) {
    const peerBundle = bundle(name)
    const sender = seededIdentity()
    const peer = seededIdentity()
    const peerFriends = new FileFriendStore(`${peerBundle.agentRoot}/friends`)
    await upsertAgentPeer(peerFriends, { name: "Sender", agentId: sender.did, trustLevel: "family", a2a: { did: sender.did, agentId: sender.did, endpointUrl: "https://sender.example/a2a" } })
    const senderOnPeer = (await peerFriends.findByExternalId("a2a-agent", sender.did))!
    await peerFriends.put(senderOnPeer.id, { ...senderOnPeer, admissionState: "active" })
    const startPeer = (turnRunner: A2ATurnRunner): Promise<A2AServerHandle> =>
      startA2AServer({ agentName: peerBundle.agentName, agentRoot: peerBundle.agentRoot, port: 0, identity: peer, turnRunner })
    const accepted = (message: unknown) => ({ message, configuration: { returnImmediately: true } })
    /** A sealed share whose sender asks to be answered once it is taken, as SendMessage params. */
    const share = () => {
      const sealed = sealEnvelope({ sodium, envelope: { subject: { missionKey: `dm:${sender.did}:${peer.did}`, title: "Direct message" }, fromAgentId: sender.did, intent: "offer", note: "hello", issuedAt: new Date().toISOString() }, friendsKind: "coordination", fromIdentity: sender, recipientDid: peer.did, recipientX25519Pub: peer.x25519Pub })
      return accepted(wrapInDataPart({ sealedEnvelope: sealed, recipientDid: peer.did }))
    }
    /** Send one, and check that the sender was answered before the turn ended. */
    const send = async (server: A2AServerHandle, params: unknown) => {
      expect(taskOf(await postRpc(server, "SendMessage", params)).status.state).toBe("TASK_STATE_WORKING")
    }
    const sendChat = (server: A2AServerHandle, text: string) => {
      const chat = sealChatMessage({ sodium, from: sender, recipientDid: peer.did, recipientEd25519Pub: peer.ed25519Pub, text, conversationId: "chat-1" })
      return send(server, accepted({ messageId: `chat-${text}`, parts: chat.parts }))
    }
    /** Take a chat, then die in its turn. */
    const crashMidChat = async (text: string): Promise<string> => {
      const crashed = await startPeer(() => new Promise(() => undefined))
      closers.push(() => crashed.close())
      await sendChat(crashed, text)
      return pendingIds(peerBundle.agentRoot)[0]!
    }
    return { peerBundle, peerFriends, startPeer, share, send, sendChat, crashMidChat, sender, peer }
  }

  it("records a failure when a message fails before its turn could start", async () => {
    const setup = await acceptingPeer("a2a-outcome-pre-turn-throw")
    const registry = vi.spyOn(relationshipAuthorization, "loadRelationshipCapabilityRegistry").mockReturnValue({} as never)
    const evaluator = vi.spyOn(relationshipAuthorization, "createRelationshipAuthorizationEvaluator").mockImplementation(() => { throw new Error("registry unreadable") })
    const turns: A2ATurnRunnerInput[] = []
    try {
      const server = await setup.startPeer(async (input) => { turns.push(input); return { response: "unused" } })
      closers.push(() => server.close())
      await setup.sendChat(server, "hello")
      await vi.waitFor(() => expect(outcomes(setup.peerBundle.agentRoot)).toEqual([expect.objectContaining({ outcome: "failed", detail: "registry unreadable" })]))
    } finally {
      registry.mockRestore()
      evaluator.mockRestore()
    }
    expect(turns).toEqual([])
    expect(pendingIds(setup.peerBundle.agentRoot)).toEqual([])
  }, 30_000)

  it("replays an accepted chat at the next start as the verified sender, and seals the reply to it", async () => {
    const setup = await acceptingPeer("a2a-outcome-chat-replay")
    const inboundId = await setup.crashMidChat("are you there?")

    const turns: A2ATurnRunnerInput[] = []
    const next = await setup.startPeer(async (input) => { turns.push(input); return { response: "yes" } })
    closers.push(() => next.close())
    await next.replayed
    expect(turns.map((turn) => turn.message)).toEqual(["are you there?"])
    expect(turns[0]).toMatchObject({ peerAgentId: setup.sender.did, peerName: "Sender" })
    expect(readInboundOutcome(setup.peerBundle.agentRoot, "a2a", inboundId)).toMatchObject({ outcome: "answered", attempts: 2 })
    const taskDir = path.join(setup.peerBundle.agentRoot, "state", "a2a", "tasks")
    const [task] = fs.readdirSync(taskDir).map((name) => JSON.parse(fs.readFileSync(path.join(taskDir, name), "utf-8")) as A2ATask)
    expect(task?.status.state).toBe("TASK_STATE_COMPLETED")
    // The reply is sealed: no text part carries the plaintext, and only the sender can open it. (A substring check on the
    // serialized envelope fails whenever random base64 happens to contain "yes".)
    expect(task?.status.message?.parts.filter((part) => part.text !== undefined)).toEqual([])
    const opened = await openChatMessage({ sodium, self: setup.sender, message: task!.status.message!, senderDid: setup.peer.did, senderEd25519Pub: setup.peer.ed25519Pub })
    expect(opened).toMatchObject({ ok: true, text: "yes" })
  }, 30_000)

  it("does not mistake base64 that spells the reply for plaintext in a sealed reply", () => {
    // The nonce from main run 46914362692, which contains "yes" by chance.
    const sealed = { parts: [{ kind: "data" as const, data: { sealed: { n: "u0P4Xgscyesx38ZHil30xj6asbrYTP8V" } } }] }
    expect(JSON.stringify(sealed)).toContain("yes")
    expect(sealed.parts.filter((part) => part.kind !== "data")).toEqual([])
  })

  it("records a pending accepted chat as failed when its sender's friend record is gone", async () => {
    const setup = await acceptingPeer("a2a-outcome-chat-unfriended")
    const inboundId = await setup.crashMidChat("hello")
    const senderOnPeer = (await setup.peerFriends.findByExternalId("a2a-agent", setup.sender.did))!
    await setup.peerFriends.delete(senderOnPeer.id)

    const turns: A2ATurnRunnerInput[] = []
    const next = await setup.startPeer(async (input) => { turns.push(input); return { response: "unused" } })
    closers.push(() => next.close())
    await next.replayed
    expect(turns).toEqual([])
    expect(readInboundOutcome(setup.peerBundle.agentRoot, "a2a", inboundId)).toMatchObject({ outcome: "failed", detail: expect.stringContaining("friend record") })
  }, 30_000)

  it("records a pending accepted chat as failed when the agent comes back without its A2A identity", async () => {
    const setup = await acceptingPeer("a2a-outcome-chat-no-identity")
    const inboundId = await setup.crashMidChat("hello")

    const next = await start({ agentName: setup.peerBundle.agentName, agentRoot: setup.peerBundle.agentRoot, port: 0, turnRunner: async () => ({ response: "unused" }) })
    await next.replayed
    expect(readInboundOutcome(setup.peerBundle.agentRoot, "a2a", inboundId)).toMatchObject({ outcome: "failed", detail: expect.stringContaining("A2A identity") })
  }, 30_000)

  it("replays an accepted message whose process died mid-turn at the next start, counting the attempt", async () => {
    const setup = await acceptingPeer("a2a-outcome-crash-accepted")

    // The first process takes it and hangs in the turn: it dies before answering.
    const crashed = await setup.startPeer(() => new Promise(() => undefined))
    closers.push(() => crashed.close())
    await setup.send(crashed, setup.share())
    const [inboundId] = pendingIds(setup.peerBundle.agentRoot)

    const turns: A2ATurnRunnerInput[] = []
    const next = await setup.startPeer(async (input) => { turns.push(input); return { response: "got it" } })
    closers.push(() => next.close())
    await next.replayed
    expect(turns.map((turn) => turn.message)).toEqual([`[a2a] received coordination (seeded) from ${setup.sender.did}`])
    expect(readInboundOutcome(setup.peerBundle.agentRoot, "a2a", inboundId!)).toMatchObject({ outcome: "answered", attempts: 2 })
  }, 30_000)

  it("keeps an accepted message pending, without using up its attempts, when shutdown stops its turn", async () => {
    const setup = await acceptingPeer("a2a-outcome-accepted-shutdowns")

    // Four processes in a row are shut down cleanly mid-turn: restarts alone never use up a message.
    for (let restart = 1; restart <= 4; restart += 1) {
      const held = heldTurn()
      const server = await setup.startPeer(held.runner)
      if (restart === 1) await setup.send(server, setup.share())
      await held.started
      await server.close()
      expect(openInboundJournal(setup.peerBundle.agentRoot, "a2a").pending().map((entry) => entry.attempts)).toEqual([0])
    }
    const [inboundId] = pendingIds(setup.peerBundle.agentRoot)

    const last = await setup.startPeer(async () => ({ response: "back now" }))
    closers.push(() => last.close())
    await last.replayed
    expect(readInboundOutcome(setup.peerBundle.agentRoot, "a2a", inboundId!)).toMatchObject({ outcome: "answered", attempts: 1 })
  }, 30_000)

  it("records an accepted message as failed once processes have died in its turn three times", async () => {
    const setup = await acceptingPeer("a2a-outcome-accepted-attempts")

    // Three processes in a row die mid-turn, without a clean shutdown.
    for (let attempt = 1; attempt <= 3; attempt += 1) {
      const crashed = await setup.startPeer(() => new Promise(() => undefined))
      closers.push(() => crashed.close())
      if (attempt === 1) await setup.send(crashed, setup.share())
      await vi.waitFor(() => expect(openInboundJournal(setup.peerBundle.agentRoot, "a2a").pending().map((entry) => entry.attempts)).toEqual([attempt]))
    }
    const [inboundId] = pendingIds(setup.peerBundle.agentRoot)

    const turns: A2ATurnRunnerInput[] = []
    const last = await setup.startPeer(async (input) => { turns.push(input); return { response: "too late" } })
    closers.push(() => last.close())
    await last.replayed
    expect(turns).toEqual([])
    expect(readInboundOutcome(setup.peerBundle.agentRoot, "a2a", inboundId!)).toMatchObject({ outcome: "failed", attempts: 3, detail: expect.stringContaining("3 attempts") })
  }, 30_000)

  it("does not replay an accepted message whose crashed turn already messaged someone, and records what went out", async () => {
    const setup = await acceptingPeer("a2a-outcome-accepted-spoke-crash")

    // The turn sends Ari a message through a tool, then the process dies before the turn ends.
    const crashed = await setup.startPeer((input) => {
      input.onOutwardSend?.({ kind: "tool:send_message", sentAt: "2026-11-22T10:00:00.000Z", outboundRecordId: null, textHash: "sha256:abc", textLength: 16 })
      return new Promise(() => undefined)
    })
    closers.push(() => crashed.close())
    await setup.send(crashed, setup.share())
    await vi.waitFor(() => expect(openInboundJournal(setup.peerBundle.agentRoot, "a2a").pending().map((entry) => entry.spoke)).toEqual([true]))
    const [pending] = openInboundJournal(setup.peerBundle.agentRoot, "a2a").pending()
    expect(pending!.spokeRecords).toEqual([expect.objectContaining({ kind: "tool:send_message", sentAt: "2026-11-22T10:00:00.000Z" })])

    const turns: A2ATurnRunnerInput[] = []
    const next = await setup.startPeer(async (input) => { turns.push(input); return { response: "again" } })
    closers.push(() => next.close())
    await next.replayed
    // Running it again would send that message a second time.
    expect(turns).toEqual([])
    expect(readInboundOutcome(setup.peerBundle.agentRoot, "a2a", pending!.id)).toMatchObject({
      outcome: "failed",
      attempts: 1,
      detail: expect.stringContaining("tool:send_message at 2026-11-22T10:00:00.000Z"),
    })
  }, 30_000)

  it("records an accepted message as failed, not pending, when shutdown stops a turn that already messaged someone", async () => {
    const setup = await acceptingPeer("a2a-outcome-accepted-spoke-shutdown")

    const held = heldTurn()
    const server = await setup.startPeer(async (input) => {
      input.onOutwardSend?.({ kind: "tool:surface", sentAt: "2026-11-22T10:00:00.000Z", outboundRecordId: null, textHash: null, textLength: null })
      return held.runner(input)
    })
    await setup.send(server, setup.share())
    await held.started
    const [inboundId] = pendingIds(setup.peerBundle.agentRoot)
    await server.close()
    expect(pendingIds(setup.peerBundle.agentRoot)).toEqual([])
    expect(readInboundOutcome(setup.peerBundle.agentRoot, "a2a", inboundId!)).toMatchObject({ outcome: "failed", detail: expect.stringContaining("tool:surface") })
  }, 30_000)

  it("leaves an accepted message pending, untried, when it arrives while the server is shutting down", async () => {
    const setup = await acceptingPeer("a2a-outcome-accepted-closing")

    const held = heldTurn()
    const turns: A2ATurnRunnerInput[] = []
    const server = await setup.startPeer(async (input) => { turns.push(input); return held.runner(input) })
    await setup.send(server, setup.share())
    await held.started
    // The second request is open, with its body still on the way, when the shutdown begins.
    const body = JSON.stringify({ jsonrpc: "2.0", id: "rpc-1", method: "SendMessage", params: setup.share() })
    const open = http.request(server.endpointUrl, { method: "POST", headers: { "content-type": "application/json", "content-length": Buffer.byteLength(body), connection: "close" } })
    const answeredLate = new Promise<void>((resolve, reject) => { open.on("error", reject).on("response", (response) => response.resume().on("end", resolve)) })
    const arrived = new Promise((resolve) => server.server.once("request", resolve))
    open.write(body.slice(0, 10))
    await arrived
    const closed = server.close()
    open.end(body.slice(10))
    await Promise.all([answeredLate, closed])
    // Both stay recorded with no attempt spent: the first was stopped, the second never ran.
    expect(openInboundJournal(setup.peerBundle.agentRoot, "a2a").pending().map((entry) => entry.attempts)).toEqual([0, 0])
    expect(turns).toHaveLength(1)

    const answered: string[] = []
    const next = await setup.startPeer(async (input) => { answered.push(input.message); return { response: "ok" } })
    closers.push(() => next.close())
    await next.replayed
    expect(answered).toHaveLength(2)
    expect(pendingIds(setup.peerBundle.agentRoot)).toEqual([])
  }, 30_000)
})
