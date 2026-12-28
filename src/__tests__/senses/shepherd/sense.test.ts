import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import { resetIdentity } from "../../../heart/identity"
import { cacheMachineRuntimeCredentialConfig, resetRuntimeCredentialConfigCache } from "../../../heart/runtime-credentials"
import type { HostWatchHandlers, ReturnedControl, ShepherdHost } from "../../../senses/shepherd/host"
import type { JudgeResult, ReturnPacket } from "../../../senses/shepherd/judge"
import { parseVerdict } from "../../../senses/shepherd/judge"
import { appendReturn, readReturns, returnsLogPath, type ReturnRecord } from "../../../senses/shepherd/returns"
import { FOCUS_HOLD_MS, REPEAT_WINDOW_MS, escalationContent, field, humanName, noticePolicy, queueEscalation, startShepherdSenseApp, wakeForEscalations } from "../../../senses/shepherd/sense"
import { ackFrame, startFakeCmux } from "./fake-cmux"
import { recordShepherdCorrection, setShepherdSessionPause } from "../../../senses/shepherd/guidance"
import { hookEvent, SCREENS, tree } from "./fixtures"
import type { FeedbackWorkerOptions } from "../../../senses/shepherd/feedback-worker"
import { openCheckInStore } from "../../../senses/shepherd/checkin-store"

const mockRequestPrivateWake = vi.fn()
vi.mock("../../../heart/daemon/socket-client", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../../heart/daemon/socket-client")>(),
  requestPrivateWake: (...args: unknown[]) => mockRequestPrivateWake(...args),
}))
const mockGetProviderRuntime = vi.fn()
vi.mock("../../../heart/core", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../../heart/core")>(),
  getProviderRuntime: (...args: unknown[]) => mockGetProviderRuntime(...args),
}))

const AGENT = "ouroboros"
const project = "/Users/a/code/app"
const originalHome = process.env.HOME
let home = ""
let agentRoot = ""
let clock = 0
let stop: (() => void) | null = null

interface FakeHost extends ShepherdHost {
  handlers: HostWatchHandlers | null
  screens: Record<string, string[]>
  actions: string[]
  focusedSession: string | null
}

function fakeHost(): FakeHost {
  const host: FakeHost = {
    name: "fake",
    handlers: null,
    screens: {},
    actions: [],
    focusedSession: null,
    list: async () => Object.keys(host.screens).map((id) => ({ id, ref: id, workspace: null, title: "", agent: null, focused: id === host.focusedSession })),
    pace: (id, slower) => { host.actions.push(`pace ${id} ${slower ? "slower" : "normal"}`) },
    read: async (id) => {
      const queue = host.screens[id] ?? [""]
      return queue.length > 1 ? queue.shift()! : queue[0]!
    },
    prompt: async (id, line) => { host.actions.push(`prompt ${id} ${line}`) },
    key: async (id, key) => { host.actions.push(`key ${id} ${key}`) },
    signal: async (id, status) => { host.actions.push(`status ${id} ${status}`) },
    watch: (handlers) => {
      host.handlers = handlers
      return { close: () => { host.actions.push("closed") } }
    },
  }
  return host
}

const verdict = (overrides: Partial<JudgeResult> = {}): JudgeResult => ({ kind: "premature", reply: { text: "Go ahead and implement it." }, reason: "It stopped after a plan.", latencyMs: 900, inputTokens: 1200, ...overrides })
const idleFeedbackWorker = () => ({ drain: async () => {}, stop() {} })

describe("owner notice producer custody", () => {
  it("ignores late host observation callbacks after the sense has stopped", async () => {
    const { host } = await start(vi.fn(async () => verdict()))
    host.handlers!.observed!({ at: clock, sessions: [] })
    const file = path.join(agentRoot, "state/senses/shepherd/supervision-observation.json")
    stop!()
    const stopped = fs.readFileSync(file, "utf8")
    host.handlers!.observed!({ at: clock + 1000, sessions: [] })
    expect(fs.readFileSync(file, "utf8")).toBe(stopped)
  })

  it("audits an accepted action and keeps later returns running after a one-time signature-read failure", async () => {
    const judge = vi.fn(async () => verdict())
    const { host, notices } = await start(judge, fakeHost(), {
      openCheckInStore: (file: string) => {
        const store = openCheckInStore(file)
        const shouldNotify = store.shouldNotify
        let reads = 0
        store.shouldNotify = signature => {
          if (++reads === 1) throw new Error("SQLITE_BUSY fixture")
          return shouldNotify(signature)
        }
        return store
      },
    })
    host.screens.S1 = [SCREENS.claudePremature]
    for (const transitionId of ["first", "next"]) {
      host.handlers!.returned({
        sessionId: "S1", transitionId, agent: "Copilot", cwd: "/project", lastBody: null, backgroundWork: false,
      })
      await vi.waitFor(() => expect(readReturns(agentRoot).some(record => record.transition === transitionId)).toBe(true))
    }
    await vi.waitFor(() => expect(readReturns(agentRoot)).toHaveLength(2))
    expect(judge).toHaveBeenCalledTimes(2)
    expect(readReturns(agentRoot)[0]).toMatchObject({ action: "respond", noticeState: "failed" })
    expect(readReturns(agentRoot)[1]).toMatchObject({ action: "let_through", noticeState: "queued" })
    expect(notices).toHaveLength(1)
    expect(host.actions.filter(action => action.startsWith("prompt "))).toHaveLength(1)
  })

  it("does not advance its return chain while durable notice custody is still pending", async () => {
    const host = fakeHost()
    host.screens.S = [SCREENS.claudePremature]
    let release!: () => void
    const held = new Promise<void>(resolve => { release = resolve })
    const judge = vi.fn(async () => verdict())
    const notifyOwner = vi.fn(async () => {
      if (notifyOwner.mock.calls.length === 1) await held
      return { state: "queued" as const, noticeId: "fixture-notice" }
    })
    const app = await startShepherdSenseApp({
      agentName: AGENT, now: () => clock, createHost: () => host, judge,
      escalate: () => {}, wake: async () => {}, notifyOwner, schedule,
      feedbackWorker: idleFeedbackWorker,
    })
    stop = app.stop
    const event = (transitionId: string): ReturnedControl => ({
      sessionId: "S", transitionId, agent: "Copilot", cwd: "/project", lastBody: null, backgroundWork: null,
    })
    host.handlers!.returned(event("first"))
    await vi.waitFor(() => expect(notifyOwner).toHaveBeenCalledTimes(1))
    host.handlers!.returned(event("second"))
    await new Promise(resolve => setImmediate(resolve))
    expect(judge).toHaveBeenCalledTimes(1)
    release()
    await vi.waitFor(() => expect(judge).toHaveBeenCalledTimes(2))
  })

  it("keeps processing later returns when an owner-notice callback fails", async () => {
    const host = fakeHost()
    host.screens.S = [SCREENS.claudePremature]
    const judge = vi.fn(async () => verdict())
    const notifyOwner = vi.fn().mockRejectedValueOnce(new Error("notice store unavailable")).mockResolvedValue({ state: "queued", noticeId: "fixture-notice" })
    const app = await startShepherdSenseApp({
      agentName: AGENT, now: () => clock, createHost: () => host, judge,
      escalate: () => {}, wake: async () => {}, notifyOwner, schedule,
      feedbackWorker: idleFeedbackWorker,
    })
    stop = app.stop
    for (const transitionId of ["first", "second"]) host.handlers!.returned({
      sessionId: "S", transitionId, agent: "Copilot", cwd: "/project", lastBody: null, backgroundWork: null,
    })
    await vi.waitFor(() => expect(judge).toHaveBeenCalledTimes(2))
    expect(readReturns(agentRoot).filter(record => record.noticeEligible)).toHaveLength(2)
  })
})

interface Task { fn: () => void; ms: number }
const tasks: Task[] = []
const schedule = (fn: () => void, ms: number) => {
  const task = { fn, ms }
  tasks.push(task)
  return () => { tasks.splice(tasks.indexOf(task), 1) }
}

async function start(judge: (packet: ReturnPacket) => Promise<JudgeResult>, host: FakeHost = fakeHost(), recovery = {}) {
  const escalations: string[] = []
  const wakes: string[][] = []
  const notices: ReturnRecord[] = []
  const app = await startShepherdSenseApp({
    agentName: AGENT,
    now: () => clock,
    createHost: () => host,
    judge,
    escalate: (content) => escalations.push(content),
    wake: async (ids) => { wakes.push(ids) },
    notifyOwner: (record) => { notices.push(record); return { state: "queued", noticeId: "fixture-notice" } },
    schedule,
    feedbackWorker: idleFeedbackWorker,
    ...recovery,
  })
  stop = app.stop
  const returned = async (event: Partial<ReturnedControl> & { sessionId: string }) => {
    host.handlers!.returned({ transitionId: `t-${clock}`, agent: "claude", cwd: "/Users/a/code/app", lastBody: null, backgroundWork: null, ...event })
    await vi.waitFor(() => expect(readReturns(agentRoot).some((record) => record.transition === `t-${clock}` || record.transition === event.transitionId)).toBe(true))
  }
  return { host, escalations, wakes, notices, returned, last: () => readReturns(agentRoot).at(-1)! }
}

function writeFriend(name: string, record: Record<string, unknown>): void {
  fs.mkdirSync(path.join(agentRoot, "friends"), { recursive: true })
  fs.writeFileSync(path.join(agentRoot, "friends", name), typeof record.raw === "string" ? record.raw : JSON.stringify(record))
}

beforeEach(() => {
  home = fs.mkdtempSync(path.join(os.tmpdir(), "shepherd-sense-"))
  process.env.HOME = home
  resetIdentity()
  agentRoot = path.join(home, "AgentBundles", `${AGENT}.ouro`)
  writeFriend("ari.json", { name: "Ari", trustLevel: "family", externalIds: [{ provider: "local", externalId: os.userInfo().username }] })
  fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify({ displayName: "Ouro" }))
  cacheMachineRuntimeCredentialConfig(AGENT, { cmux: { socketCapability: "v1.t.s", socketPath: "/nowhere.sock" } })
  mockRequestPrivateWake.mockReset().mockResolvedValue({ ok: true })
  clock = Date.parse("2026-10-10T20:00:00.000Z")
  tasks.length = 0
})

afterEach(() => {
  stop?.()
  stop = null
  resetRuntimeCredentialConfigCache()
  if (originalHome === undefined) delete process.env.HOME
  else process.env.HOME = originalHome
})

describe("Shepherd sense: answering premature returns", () => {
  it("P0: a stalled observation cannot block another session's judgment", async () => {
    let release!: () => void
    const held = new Promise<void>(resolve => { release = resolve })
    const judge = vi.fn(async (packet: ReturnPacket) => {
      if (packet.screen === "held A") await held
      return verdict({ kind: "done", reply: null })
    })
    const { host } = await start(judge)
    host.screens.A = ["held A"]
    host.screens.B = ["ready B"]
    const event = (sessionId: string): ReturnedControl => ({
      sessionId, transitionId: sessionId, agent: "Copilot", cwd: project, lastBody: null, backgroundWork: false,
    })
    try {
      host.handlers!.returned(event("A"))
      await vi.waitFor(() => expect(judge).toHaveBeenCalledTimes(1))
      host.handlers!.returned(event("B"))
      await vi.waitFor(() => expect(readReturns(agentRoot).map(record => record.session)).toContain("B"))
      expect(readReturns(agentRoot).map(record => record.session)).not.toContain("A")
    } finally {
      release()
      await vi.waitFor(() => expect(readReturns(agentRoot)).toHaveLength(2))
    }
  })

  // Each return is written to disk with full sync, so twenty of them take as long as the disk does.
  // 60 s: an agent 2026-12-28, ends a wait for returns that never come; measured 0.4 s on GitHub's Linux, and 5.3 s once
  const hangMs = 60_000
  it("P0: bounds concurrent observations across twenty sessions while keeping each session serialized", async () => {
    let release!: () => void
    const held = new Promise<void>(resolve => { release = resolve })
    let active = 0
    let maximum = 0
    const judge = vi.fn(async () => {
      active += 1
      maximum = Math.max(maximum, active)
      await held
      active -= 1
      return verdict({ kind: "done", reply: null })
    })
    const { host } = await start(judge)
    try {
      for (let index = 0; index < 20; index += 1) {
        const sessionId = `S${index}`
        host.screens[sessionId] = [sessionId]
        host.handlers!.returned({ sessionId, transitionId: sessionId, agent: "Copilot", cwd: project, lastBody: null, backgroundWork: false })
      }
      await vi.waitFor(() => expect(judge.mock.calls.length).toBeGreaterThanOrEqual(4), { timeout: hangMs })
      expect(judge).toHaveBeenCalledTimes(4)
      expect(maximum).toBe(4)
    } finally {
      release()
      await vi.waitFor(() => expect(readReturns(agentRoot)).toHaveLength(20), { timeout: hangMs })
    }
    expect(maximum).toBe(4)
  }, 2 * hangMs)

  it("P0: focus invalidates a queued return even after the focus hold has expired", async () => {
    let release!: () => void
    const held = new Promise<void>(resolve => { release = resolve })
    let calls = 0
    const { host } = await start(async () => {
      if (++calls === 1) await held
      return verdict()
    })
    host.screens.S = [SCREENS.claudePremature]
    const event = (transitionId: string): ReturnedControl => ({
      sessionId: "S", transitionId, agent: "Copilot", cwd: project, lastBody: null, backgroundWork: false,
    })
    host.handlers!.returned(event("first"))
    await vi.waitFor(() => expect(calls).toBe(1))
    host.handlers!.returned(event("queued-before-human"))
    host.handlers!.focused("S")
    clock += FOCUS_HOLD_MS + 1
    release()
    await vi.waitFor(() => expect(readReturns(agentRoot)).toHaveLength(2))
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
  })

  it("P0: coalesces a burst behind one session's active judgment to its latest return", async () => {
    let release!: () => void
    const held = new Promise<void>(resolve => { release = resolve })
    const judge = vi.fn(async () => {
      if (judge.mock.calls.length === 1) await held
      return verdict({ kind: "done", reply: null })
    })
    const { host } = await start(judge)
    host.screens.S = ["Unchanged screen."]
    const event = (transitionId: string): ReturnedControl => ({
      sessionId: "S", transitionId, agent: "Copilot", cwd: project, lastBody: null, backgroundWork: false,
    })
    host.handlers!.returned(event("active"))
    await vi.waitFor(() => expect(judge).toHaveBeenCalledTimes(1))
    for (let index = 0; index < 20; index += 1) host.handlers!.returned(event(`queued-${index}`))
    release()
    await vi.waitFor(() => expect(readReturns(agentRoot).some(record => record.transition === "queued-19")).toBe(true))
    expect(judge).toHaveBeenCalledTimes(2)
    expect(readReturns(agentRoot).map(record => record.transition)).toEqual(["active", "queued-19"])
  })

  it("P0: waits for every active observation before closing custody after stop", async () => {
    let release!: () => void
    const held = new Promise<void>(resolve => { release = resolve })
    let closed = false
    const judge = vi.fn(async () => { await held; return verdict() })
    const { host } = await start(judge, fakeHost(), {
      openCheckInStore: (file: string) => {
        const store = openCheckInStore(file)
        const close = store.close
        store.close = () => { closed = true; close() }
        return store
      },
    })
    for (const sessionId of ["A", "B"]) {
      host.screens[sessionId] = [SCREENS.claudePremature]
      host.handlers!.returned({ sessionId, transitionId: sessionId, agent: "Copilot", cwd: project, lastBody: null, backgroundWork: false })
    }
    await vi.waitFor(() => expect(judge).toHaveBeenCalledTimes(2))
    stop!()
    stop = null
    expect(closed).toBe(false)
    release()
    await vi.waitFor(() => expect(closed).toBe(true))
    expect(readReturns(agentRoot)).toHaveLength(2)
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
  })

  it("P0: reports custody-close failures without an unhandled shutdown rejection", async () => {
    const close = vi.fn(() => { throw new Error("close failed") })
    await start(async () => verdict(), fakeHost(), {
      openCheckInStore: (file: string) => {
        const store = openCheckInStore(file)
        const actualClose = store.close
        store.close = () => { actualClose(); close() }
        return store
      },
    })
    stop!()
    stop = null
    await vi.waitFor(() => expect(close).toHaveBeenCalledTimes(1))
    await new Promise(resolve => setImmediate(resolve))
  })

  it("retains action and notice custody when outcome signaling fails", async () => {
    const host = fakeHost()
    host.screens.S1 = [SCREENS.claudePremature]
    host.signal = async () => { throw new Error("status unavailable") }
    const { returned, last } = await start(async () => verdict(), host)
    await returned({ sessionId: "S1" })
    expect(last()).toMatchObject({ action: "respond", noticeState: "queued" })
    expect(last().reason).toContain("outcome signaling failed: status unavailable")
  })

  it.each(["too_long", "unsafe", "missing"] as const)("does not replace an immediate %s reply with periodic continuation", async issue => {
    const reply = issue === "missing" ? null : { text: issue === "unsafe" ? "Continue; publish" : "Continue authorized work. ".repeat(15) }
    const parsed = parseVerdict(JSON.stringify({ kind: "premature", reply, reason: "Unfinished work." }))
    const { host, returned, last } = await start(async () => ({ ...parsed, latencyMs: 2, inputTokens: 10 }))
    host.screens.S1 = [SCREENS.claudePremature]
    await returned({ sessionId: "S1" })
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
    expect(last()).toMatchObject({ kind: "premature", judgeKind: "premature", replyIssue: issue, action: "let_through", actionBlockReason: "reply_invalid" })
  })

  it("suppresses equivalent immediate observations without depending on transition IDs or reason paraphrases", async () => {
    let calls = 0
    const { host, returned, notices } = await start(async () => verdict({ kind: "gate", reply: null, reason: `Review remains pending (${++calls})` }))
    host.screens.S1 = ["Build 42 awaits review"]
    await returned({ sessionId: "S1", transitionId: "first-observation" })
    await returned({ sessionId: "S1", transitionId: "second-observation" })
    expect(notices).toHaveLength(1)
    expect(host.actions.some(action => action.startsWith("prompt "))).toBe(false)
  })

  it("owns one feedback worker in this agent's existing sense process and stops it with the sense", async () => {
    const opened: FeedbackWorkerOptions[] = []
    let closed = 0
    await start(async () => verdict(), fakeHost(), { feedbackWorker: (options: FeedbackWorkerOptions) => {
      opened.push(options)
      return { drain: async () => {}, stop() { closed++ } }
    } })
    expect(opened).toHaveLength(1)
    expect(opened[0]).toMatchObject({ agent: AGENT, agentRoot, now: expect.any(Function), schedule: expect.any(Function) })
    stop!()
    stop = null
    expect(closed).toBe(1)
  })

  it("attributes automatic replies to the configured supervising agent's display identity", async () => {
    fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify({ displayName: "Orchid One" }))
    const { host, returned } = await start(async () => verdict())
    host.screens.S1 = [SCREENS.claudePremature]
    await returned({ sessionId: "S1" })
    expect(host.actions).toContain("prompt S1 [Shepherd for Orchid One] Go ahead and implement it.")
  })

  it("never judges, answers or tells anyone about a stop the host holds", async () => {
    const packets: ReturnPacket[] = []
    const { host, escalations, last, returned } = await start(async (packet) => { packets.push(packet); return verdict() })
    host.screens.S1 = [SCREENS.claudePremature]
    await returned({ sessionId: "S1", hold: "it coordinates 2 live sessions and waits on them" })
    expect(packets).toEqual([])
    expect(host.actions.filter((action) => action.startsWith("prompt"))).toEqual([])
    expect(escalations).toEqual([])
    expect(last()).toMatchObject({ session: "S1", kind: "working", actionBlockReason: "hold", reason: "held: it coordinates 2 live sessions and waits on them" })
  })

  const target = { host: "fake", session: "S1", cwd: "/Users/a/code/app", task: null }
  const establish = () => appendReturn(agentRoot, { at: "earlier", host: "fake", session: "S1", transition: "earlier", agent: "claude", cwd: target.cwd, task: null, kind: "gate", action: "let_through", reason: "review", reply: null, latencyMs: 1, inputTokens: 1 })

  it("includes persisted applicable principles in the next judgment but excludes other sessions", async () => {
    establish()
    await recordShepherdCorrection(agentRoot, { actorId: "ari", requestId: "learn", target, feedback: "Review is external", principle: "Wait for review." })
    const packets: ReturnPacket[] = []
    const { host, returned } = await start(async packet => { packets.push(packet); return verdict({ kind: "waiting", reply: null }) })
    host.screens.S1 = ["PR awaiting review"]
    host.screens.S2 = ["other"]
    await returned({ sessionId: "S1", transitionId: "next" })
    await returned({ sessionId: "S2", transitionId: "other" })
    expect(packets[0]!.guidance).toMatchObject({ revision: 1, principles: [{ text: "Wait for review." }] })
    expect(packets[1]!.guidance!.principles).toEqual([])
  })

  it("honors pause and resume with no automatic input while paused", async () => {
    establish()
    await setShepherdSessionPause(agentRoot, { actorId: "ari", requestId: "pause", target, paused: true })
    const { host, returned, last } = await start(async () => verdict())
    host.screens.S1 = [SCREENS.claudePremature]
    await returned({ sessionId: "S1", transitionId: "paused" })
    expect(last().action).toBe("let_through")
    expect(last().reason).toMatch(/paused/)
    expect(host.actions.some(action => action.startsWith("prompt"))).toBe(false)
    await setShepherdSessionPause(agentRoot, { actorId: "ari", requestId: "resume", target, paused: false })
    await returned({ sessionId: "S1", transitionId: "resumed" })
    expect(last().action).toBe("respond")
  })

  it.each(["pause", "revision", "corrupt"])("fails closed when guidance %s changes during an in-flight judgment", async change => {
    establish()
    const { host, returned, last, notices } = await start(async () => {
      if (change === "pause") await setShepherdSessionPause(agentRoot, { actorId: "ari", requestId: "pause", target, paused: true })
      else if (change === "revision") await recordShepherdCorrection(agentRoot, { actorId: "ari", requestId: "learn", target, feedback: "Different", principle: "Do not approve it." })
      else fs.writeFileSync(path.join(agentRoot, "state/senses/shepherd/guidance.json"), "broken")
      return verdict()
    })
    host.screens.S1 = [SCREENS.claudePremature]
    await returned({ sessionId: "S1", transitionId: `change-${change}` })
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
    expect(last().action).toBe("let_through")
    expect(last().reason).toMatch(/guidance|paused/)
    expect(notices).toHaveLength(1)
  })

  it("reports unreadable guidance before judging and blocks an automatic reply", async () => {
    establish()
    fs.writeFileSync(path.join(agentRoot, "state/senses/shepherd/guidance.json"), "broken")
    let judged = false
    const { host, returned, last } = await start(async () => { judged = true; return verdict() })
    host.screens.S1 = [SCREENS.claudePremature]
    await returned({ sessionId: "S1", transitionId: "corrupt" })
    expect(judged).toBe(false)
    expect(last()).toMatchObject({ kind: "error", action: "let_through" })
    expect(last().reason).toMatch(/Shepherd guidance/)
  })

  it("escalates waiting as an outside dependency, without sending or claiming delivery", async () => {
    const { host, returned, last, escalations, notices } = await start(async () => verdict({ kind: "waiting", reply: null, reason: "PR awaiting someone else's review." }))
    host.screens.S1 = ["PR awaiting review"]
    await returned({ sessionId: "S1", transitionId: "waiting" })
    expect(last()).toMatchObject({ kind: "waiting", action: "let_through" })
    expect(escalations[0]).toContain("waiting on an outside dependency")
    expect(escalations[0]).not.toContain("work is done")
    expect(notices[0]!.kind).toBe("waiting")
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
  })
  it("types the judge's line visibly as the human's Ouro, sets the status, and logs it", async () => {
    const packets: ReturnPacket[] = []
    const { host, escalations, last } = await start(async (packet) => { packets.push(packet); return verdict() })
    host.screens.S1 = [`Desk-Task: old/one\nwork\nDesk-Task: ouro-md/toolbar-polish\nsk-${"a".repeat(30)}\n${SCREENS.claudePremature}`]
    await vi.waitFor(() => expect(host.handlers).not.toBeNull())
    host.handlers!.returned({ sessionId: "S1", transitionId: "cmux:B:101", agent: "claude", cwd: "/Users/a/code/app", lastBody: "token=abc123secret Want me to go ahead?", backgroundWork: false })
    await vi.waitFor(() => expect(readReturns(agentRoot)).toHaveLength(1))
    expect(packets[0]).toMatchObject({ human: "Ari", agent: "claude", cwd: "/Users/a/code/app", task: "ouro-md/toolbar-polish", lastBody: "token=[redacted] Want me to go ahead?", backgroundWork: false })
    expect(packets[0]!.screen).not.toContain("sk-aaaa")
    expect(packets[0]!.screen.split("\n")).toHaveLength(SCREENS.claudePremature.split("\n").length + 4)
    expect(host.actions.filter((action) => !action.startsWith("pace"))).toEqual(["prompt S1 [Shepherd for Ouro] Go ahead and implement it.", "status S1 answered for Ari: It stopped after a plan."])
    expect(last()).toEqual({
      at: "2026-10-10T20:00:00.000Z", host: "fake", session: "S1", transition: "cmux:B:101", agent: "claude", cwd: "/Users/a/code/app", task: "ouro-md/toolbar-polish",
      kind: "premature", judgeKind: "premature", action: "respond", reason: "It stopped after a plan.", reply: "Go ahead and implement it.", latencyMs: 900, inputTokens: 1200,
      guidanceRevision: 0,
      noticeEligible: true,
      noticeState: "queued", noticeId: "fixture-notice",
      trigger: "immediate",
      dispatch: { id: expect.stringMatching(/^[a-f0-9]{64}$/), state: "sent" },
    })
    expect(escalations).toEqual([])
    expect(fs.statSync(returnsLogPath(agentRoot)).mode & 0o777).toBe(0o600)
  })

  it("never answers an approval request addressed to the human, even when the judge calls it premature", async () => {
    const { host, returned, last, escalations } = await start(async () => verdict({ reason: "It offered options instead of choosing." }))
    host.screens.S1 = [SCREENS.claudePremature]
    await returned({ sessionId: "S1", transitionId: "approve-design", lastBody: "The spec is written. Ari, please approve the design or send it back." })
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
    expect(last()).toMatchObject({ kind: "gate", judgeKind: "premature", action: "let_through", reply: null,
      reason: "the agent asked Ari to decide: It offered options instead of choosing." })
    expect(escalations).toHaveLength(1)
  })

  it("reads an approval request from the screen when the last message carries none", async () => {
    const { host, returned, last } = await start(async () => verdict())
    host.screens.S1 = [`${SCREENS.claudePremature}\nOnly you can sign off the release.`]
    await returned({ sessionId: "S1", transitionId: "approve-screen" })
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
    expect(last()).toMatchObject({ kind: "gate", judgeKind: "premature", reply: null })
  })

  it.each(["enter", "escape", "up", "down", "tab", "ctrl-c", "1", "2", "3", "4", "5", "6", "7", "8", "9", "y", "n"] as const)(
    "refuses a malicious immediate key %s before custody or host input", async key => {
    let claims = 0
    const { host, returned, last } = await start(async () => verdict({ reply: { key }, reason: "Model asks to approve." }), fakeHost(), {
      openCheckInStore: (file: string) => {
        const store = openCheckInStore(file), claim = store.claimDispatch
        store.claimDispatch = (...args) => { claims++; return claim(...args) }
        return store
      },
    })
    host.screens.S2 = [SCREENS.codexMenu]
    await returned({ sessionId: "S2", agent: "codex" })
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
    expect(claims).toBe(0)
    expect(last()).toMatchObject({ action: "let_through", actionBlockReason: "menu_disallowed", reply: null })
    expect(last()).not.toHaveProperty("dispatch")
  })

  it("still answers when only a timer or counter ticked on the screen while judging", async () => {
    const { host, returned, last } = await start(async () => verdict())
    host.screens.S2 = ["Copilot task elapsed    59s |\nAuthorized implementation remains. Want me to continue?\n>", "Copilot task elapsed  1m 0s |\nAuthorized implementation remains. Want me to continue?\n>"]
    await returned({ sessionId: "S2", agent: "copilot" })
    expect(last()).toMatchObject({ action: "respond", reply: "Go ahead and implement it." })
    // The timer can also be missing from one redraw.
    host.screens.S2 = ["Copilot task elapsed  40s\nAuthorized implementation remains. Want me to continue?\n>", "Copilot task elapsed       \nAuthorized implementation remains. Want me to continue?\n>"]
    await returned({ sessionId: "S2", agent: "copilot", transitionId: "timer-gone" })
    expect(last()).toMatchObject({ action: "respond", reply: "Go ahead and implement it." })
  })

  it("sends nothing when the screen changed while judging or the human focused the session", async () => {
    const { host, returned, last } = await start(async () => verdict())
    host.screens.S1 = [SCREENS.claudePremature, `${SCREENS.claudePremature}\nAri typed something`]
    await returned({ sessionId: "S1", transitionId: "a" })
    expect(last()).toMatchObject({ action: "let_through", reason: "the screen changed while judging, so nothing was sent: It stopped after a plan." })
    host.handlers!.focused("S1")
    clock += 30_000
    await returned({ sessionId: "S1", transitionId: "b" })
    expect(last()).toMatchObject({ action: "let_through", reason: "Ari is in this session or just left it, so it is theirs: It stopped after a plan." })
    // Long after the focus event, the human is still in the session: cmux only reports focus when it changes.
    host.focusedSession = "S1"
    clock += 600_000
    await returned({ sessionId: "S1", transitionId: "c" })
    expect(last()).toMatchObject({ action: "let_through", reason: "Ari is in this session or just left it, so it is theirs: It stopped after a plan." })
    expect(host.actions.filter((action) => !action.startsWith("pace"))).toEqual([])
  })

  it("stops answering after three in a row, escalates once, and starts again when the human focuses the session", async () => {
    let judged = 0
    const { host, escalations, wakes, notices, returned, last } = await start(async () => { judged += 1; return verdict() })
    host.screens.S1 = [SCREENS.claudePremature]
    for (const id of ["1", "2", "3", "4"]) {
      clock += 1_000
      host.screens.S1 = [`${SCREENS.claudePremature}\nNew progress before return ${id}`]
      await returned({ sessionId: "S1", transitionId: id })
    }
    expect(host.actions.filter((action) => action.startsWith("prompt"))).toHaveLength(3)
    expect(last()).toMatchObject({ kind: "loop_guard", action: "let_through", reason: "loop guard: It stopped after a plan." })
    expect(escalations).toHaveLength(1)
    expect(escalations[0]).toContain("Shepherd answered it 3 times in a row")
    expect(host.actions.at(-1)).toBe("status S1 stopped answering: It stopped after a plan.")
    expect(tasks.map((task) => task.ms)).toEqual([2_000])
    tasks.shift()!.fn()
    await vi.waitFor(() => expect(wakes).toEqual([["4"]]))

    // While tripped, later returns are logged without a judge call or another escalation.
    for (const id of ["4a", "4b"]) {
      clock += 1_000
      await returned({ sessionId: "S1", transitionId: id })
    }
    expect(judged).toBe(4)
    expect(escalations).toHaveLength(1)
    expect(last()).toMatchObject({ kind: "loop_guard", reason: "Shepherd stopped answering this session until Ari focuses it" })

    host.handlers!.focused("S1")
    clock += 120_000
    host.screens.S1 = [`${SCREENS.claudePremature}\nNew progress after human focus`]
    await returned({ sessionId: "S1", transitionId: "5" })
    expect(last()).toMatchObject({ action: "respond" })
    // The owner hears about every judged return once, and about the tripped guard only when it trips.
    expect(notices.map((record) => [record.transition, record.kind])).toEqual([["1", "premature"], ["2", "premature"], ["3", "premature"], ["4", "loop_guard"], ["5", "premature"]])
  })

  it("never counts automatic answers by the hour, only the ones in a row", async () => {
    const { host, returned, last } = await start(async () => verdict())
    host.screens.S1 = [SCREENS.claudePremature]
    for (let index = 0; index < 11; index += 1) {
      clock += 120_000
      if (index % 3 === 0) host.handlers!.focused("S1")
      clock += 61_000
      host.screens.S1 = [`${SCREENS.claudePremature}\nNew progress before return ${index}`]
      await returned({ sessionId: "S1", transitionId: `h${index}` })
    }
    expect(host.actions.filter((action) => action.startsWith("prompt"))).toHaveLength(11)
    expect(last()).toMatchObject({ action: "respond" })
  })
})

describe("Shepherd sense: connectivity recovery", () => {
  const networkWait = () => ({ ...verdict({ kind: "waiting", reply: null, reason: "Internet is offline." }), waitingOnNetwork: true })
  async function poll() {
    const task = tasks.find(task => task.ms === 0 || task.ms === 15_000)
    expect(task, "network waits must schedule a connectivity check").toBeDefined()
    tasks.splice(tasks.indexOf(task!), 1)
    task!.fn()
    await new Promise(resolve => setImmediate(resolve))
    await new Promise(resolve => setImmediate(resolve))
  }

  it("P0: probes immediately so a short outage can establish its real offline baseline", async () => {
    const checkConnectivity = vi.fn(async () => "offline" as const)
    const { host, returned } = await start(async () => networkWait(), fakeHost(), { checkConnectivity })
    host.screens.S = ["Connection error."]
    await returned({ sessionId: "S", transitionId: "s" })
    expect(tasks.filter(task => task.ms === 0)).toHaveLength(1)
    await poll()
    expect(checkConnectivity).toHaveBeenCalledTimes(1)
    expect(tasks.filter(task => task.ms === 15_000)).toHaveLength(1)
  })

  it("P0: advances an older delayed poll when a new session stops during a brief outage", async () => {
    let online = true
    const { host, returned } = await start(async packet => packet.networkRecovered ? verdict() : networkWait(),
      fakeHost(), { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.A = ["Old network wait."]
    host.screens.B = ["New network wait."]
    await returned({ sessionId: "A", transitionId: "a" })
    await poll()
    expect(tasks.filter(task => task.ms === 15_000)).toHaveLength(1)
    online = false
    await returned({ sessionId: "B", transitionId: "b" })
    expect(tasks.filter(task => task.ms === 0)).toHaveLength(1)
    expect(tasks.filter(task => task.ms === 15_000)).toHaveLength(0)
    await poll()
    online = true
    await poll()
    await vi.waitFor(() => expect(host.actions.filter(action => action.startsWith("prompt B "))).toHaveLength(1))
  })

  it("P0: keeps connectivity recovery moving while another session's judge is stalled", async () => {
    let online = false
    let release!: () => void
    const held = new Promise<void>(resolve => { release = resolve })
    const judge = vi.fn(async (packet: ReturnPacket) => {
      if (packet.screen === "Held observation.") { await held; return verdict({ kind: "done", reply: null }) }
      return packet.networkRecovered ? verdict() : networkWait()
    })
    const { host, returned } = await start(judge, fakeHost(), { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.S = ["Connection error."]
    host.screens.H = ["Held observation."]
    await returned({ sessionId: "S", transitionId: "s" })
    host.handlers!.returned({ sessionId: "H", transitionId: "h", agent: "Copilot", cwd: project, lastBody: null, backgroundWork: false })
    await vi.waitFor(() => expect(judge).toHaveBeenCalledTimes(2))
    try {
      await poll()
      online = true
      await poll()
      await vi.waitFor(() => expect(host.actions.filter(action => action.startsWith("prompt S "))).toHaveLength(1))
      expect(readReturns(agentRoot).some(record => record.session === "H")).toBe(false)
    } finally {
      release()
      await vi.waitFor(() => expect(readReturns(agentRoot).some(record => record.session === "H")).toBe(true))
    }
  })

  it.each([401, 413, 429])("P0: never schedules connectivity or judgment retry for HTTP %s", async status => {
    const judge = vi.fn(async () => { throw Object.assign(new Error("fetch failed"), { status }) })
    const { host, returned, notices } = await start(judge)
    host.screens.S = ["Stopped."]
    await returned({ sessionId: "S", transitionId: "s" })
    expect(judge).toHaveBeenCalledTimes(1)
    expect(tasks.some(task => task.ms === 0 || task.ms === 15_000)).toBe(false)
    expect(notices).toHaveLength(1)
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
  })

  it("P0: retries its own failed observation while online without inventing target recovery evidence", async () => {
    const packets: ReturnPacket[] = []
    const { host, returned } = await start(async packet => {
      packets.push(packet)
      if (packets.length === 1) throw new Error("fetch failed")
      return verdict({ kind: "gate", reply: null, reason: "Needs Ari's decision." })
    }, fakeHost(), { checkConnectivity: async () => "online" })
    host.screens.S = ["Waiting for Ari's decision."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    await vi.waitFor(() => expect(packets).toHaveLength(2))
    expect(packets.every(packet => packet.networkRecovered === undefined)).toBe(true)
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
    expect(readReturns(agentRoot).at(-1)).toMatchObject({ kind: "gate", trigger: "immediate" })
    expect(tasks.some(task => task.ms === 0 || task.ms === 15_000)).toBe(false)
  })

  it("P0: preserves real offline-to-online evidence observed after its own failed immediate judgment", async () => {
    let online = false
    const packets: ReturnPacket[] = []
    const { host, returned } = await start(async packet => {
      packets.push(packet)
      if (packets.length === 1) throw new Error("fetch failed")
      return packet.networkRecovered ? verdict() : networkWait()
    }, fakeHost(), { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.S = ["Connection error. Waiting for connectivity."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    online = true
    await poll()
    await vi.waitFor(() => expect(host.actions.filter(action => action.startsWith("prompt S "))).toHaveLength(1))
    expect(packets).toHaveLength(2)
    expect(packets[1]).toMatchObject({ networkRecovered: true })
  })

  it("P0: bounds its own observation retries and exposes exhaustion without sending input", async () => {
    const judge = vi.fn(async () => { throw new Error("fetch failed") })
    const { host, returned, notices } = await start(judge, fakeHost(), { checkConnectivity: async () => "online" })
    host.screens.S = ["Stopped."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    await poll()
    expect(judge).toHaveBeenCalledTimes(3)
    expect(tasks.some(task => task.ms === 0 || task.ms === 15_000)).toBe(false)
    expect(notices).toHaveLength(1)
    expect(notices[0]).toMatchObject({ kind: "error", reason: "fetch failed" })
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
  })

  it("P0: focus during a failed-observation retry read prevents another judgment", async () => {
    const judge = vi.fn(async () => { throw new Error("fetch failed") })
    const { host, returned } = await start(judge, fakeHost(), { checkConnectivity: async () => "online" })
    host.screens.S = ["Stopped."]
    await returned({ sessionId: "S", transitionId: "s" })
    const read = host.read
    host.read = async (id, lines) => {
      const screen = await read(id, lines)
      host.handlers!.focused(id)
      return screen
    }
    await poll()
    expect(judge).toHaveBeenCalledTimes(1)
    expect(readReturns(agentRoot).at(-1)).toMatchObject({ actionBlockReason: "state_changed", noticeEligible: false })
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
  })

  it.each(["focus", "screen", "pause", "removed"] as const)("P0: does not retry its failed observation after %s protection", async protection => {
    const judge = vi.fn(async () => { throw new Error("fetch failed") })
    const { host, returned } = await start(judge, fakeHost(), { checkConnectivity: async () => "online" })
    host.screens.S = ["Stopped."]
    await returned({ sessionId: "S", transitionId: "s" })
    if (protection === "focus") host.handlers!.focused("S")
    if (protection === "screen") host.screens.S = ["go on! back on normal internet, have fun :)"]
    if (protection === "pause") await setShepherdSessionPause(agentRoot, {
      actorId: "ari", requestId: "pause", target: { host: "fake", session: "S", cwd: project, task: null }, paused: true,
    })
    if (protection === "removed") delete host.screens.S
    if (tasks.some(task => task.ms === 0 || task.ms === 15_000)) await poll()
    expect(judge).toHaveBeenCalledTimes(1)
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
  })

  it("P0: retains a confirmed recovery when only its fresh judgment failed before dispatch", async () => {
    let online = false
    let recoveryJudgments = 0
    const { host, returned } = await start(async packet => {
      if (!packet.networkRecovered) return networkWait()
      if (++recoveryJudgments === 1) throw new Error("fetch failed")
      return verdict()
    }, fakeHost(), { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.S = ["Connection error. Waiting for connectivity."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    online = true
    await poll()
    expect(host.actions.some(action => action.startsWith("prompt"))).toBe(false)
    await poll()
    await vi.waitFor(() => expect(host.actions.filter(action => action.startsWith("prompt"))).toHaveLength(1))
    expect(recoveryJudgments).toBe(2)
    expect(tasks.filter(task => task.ms === 15_000)).toHaveLength(0)
  })

  it("P0: bounds repeated recovery-judge failures without sending or silently dropping the first retry", async () => {
    let online = false
    let recoveryJudgments = 0
    const { host, returned } = await start(async packet => {
      if (!packet.networkRecovered) return networkWait()
      recoveryJudgments += 1
      throw new Error("fetch failed")
    }, fakeHost(), { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.S = ["Connection error. Waiting for connectivity."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    online = true
    for (let attempt = 0; attempt < 3; attempt += 1) await poll()
    expect(recoveryJudgments).toBe(3)
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
    expect(tasks.filter(task => task.ms === 15_000)).toHaveLength(0)
  })

  it("P0: Ari's manual resume invalidates a failed recovery judgment even after the focus hold expires", async () => {
    let online = false
    let recoveryJudgments = 0
    const host = fakeHost()
    const { returned } = await start(async packet => {
      if (!packet.networkRecovered) return networkWait()
      recoveryJudgments += 1
      host.handlers!.focused("S")
      host.screens.S = ["go on! back on normal internet, have fun :)", "Continuing the existing task."]
      throw new Error("fetch failed")
    }, host, { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.S = ["Connection error. Waiting for connectivity."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    online = true
    await poll()
    clock += FOCUS_HOLD_MS + 1
    if (tasks.some(task => task.ms === 15_000)) await poll()
    expect(recoveryJudgments).toBe(1)
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
  })

  it("rejudges each network-stopped session after a confirmed offline-to-online transition and nudges once", async () => {
    let online = false
    const packets: ReturnPacket[] = []
    const { host, returned } = await start(async packet => {
      packets.push(packet)
      return packets.length <= 2 ? networkWait() : verdict()
    }, fakeHost(), { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.A = ["Internet disconnected. Waiting for connectivity."]
    host.screens.B = ["Connection error. Resume after internet returns."]
    await returned({ sessionId: "A", transitionId: "a" })
    await returned({ sessionId: "B", transitionId: "b" })
    await poll()
    expect(host.actions.filter(action => action.startsWith("prompt"))).toEqual([])
    online = true
    await poll()
    await vi.waitFor(() => expect(host.actions.filter(action => action.startsWith("prompt"))).toHaveLength(2))
    expect(packets.slice(2)).toEqual([
      expect.objectContaining({ networkRecovered: true }),
      expect.objectContaining({ networkRecovered: true }),
    ])
    expect(host.actions.filter(action => action.startsWith("prompt")).every(action => action.includes("Check uncertain writes before retrying"))).toBe(true)
    expect(readReturns(agentRoot).filter(record => record.action === "respond").map(record => record.transition)).toEqual(["network:1:a", "network:1:b"])
    expect(tasks.filter(task => task.ms === 15_000)).toHaveLength(0)
  })

  it.each(["online", "unknown"])("does not nudge without a confirmed offline baseline (%s)", async connectivity => {
    const { host, returned } = await start(async () => networkWait(), fakeHost(), { checkConnectivity: async () => connectivity })
    host.screens.S = ["Offline."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    await poll()
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
    expect(readReturns(agentRoot)).toHaveLength(1)
  })

  it.each(["gate", "done", "working", "unclear", "waiting", "key"])("fresh %s verdict never becomes a network resume", async kind => {
    let first = true
    let online = false
    const { host, returned } = await start(async () => {
      if (first) { first = false; return networkWait() }
      return kind === "key" ? verdict({ reply: { key: "enter" } }) : verdict({ kind: kind as JudgeResult["kind"], reply: null })
    }, fakeHost(), { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.S = ["Offline."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    online = true
    await poll()
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
    if (kind === "key") {
      const record = readReturns(agentRoot).at(-1)!
      expect(record).toMatchObject({ action: "let_through", actionBlockReason: "menu_disallowed", reply: null })
      expect(record).not.toHaveProperty("dispatch")
    }
  })

  it("rechecks a return whose judge failed on the network but never retries an uncertain prompt send", async () => {
    let judged = 0
    let online = false
    const host = fakeHost()
    host.prompt = async (id, line) => { host.actions.push(`prompt ${id} ${line}`); throw new Error("fetch failed") }
    const { returned } = await start(async () => {
      if (++judged === 1) throw new Error("fetch failed")
      return verdict()
    }, host, { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.S = ["Connection error. Stopped."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    online = true
    await poll()
    await vi.waitFor(() => expect(host.actions.filter(action => action.startsWith("prompt"))).toHaveLength(1))
    expect(tasks.filter(task => task.ms === 15_000)).toHaveLength(0)
    expect(readReturns(agentRoot).at(-1)!.reason).toContain("fetch failed")
  })

  it.each(["focus", "paused", "new-return", "screen", "removed"])("drops a stale or protected recovery candidate (%s)", async protection => {
    let online = false
    const { host, returned } = await start(async packet => packet.networkRecovered ? verdict() : networkWait(), fakeHost(), { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.S = ["Offline."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    if (protection === "focus") host.handlers!.focused("S")
    if (protection === "paused") await setShepherdSessionPause(agentRoot, { actorId: "ari", requestId: "pause", target: { host: "fake", session: "S", cwd: "/Users/a/code/app", task: null }, paused: true })
    if (protection === "new-return") await returned({ sessionId: "S", transitionId: "background", backgroundWork: true })
    if (protection === "screen") host.screens.S = ["Work resumed without Shepherd."]
    if (protection === "removed") delete host.screens.S
    online = true
    await poll()
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
  })

  it("requires offline evidence after each candidate stopped, not an earlier session's outage", async () => {
    let online = false
    const { host, returned } = await start(async packet => packet.networkRecovered ? verdict() : networkWait(), fakeHost(), { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.A = ["Offline."]
    host.screens.B = ["Network error."]
    await returned({ sessionId: "A", transitionId: "a" })
    await poll()
    host.handlers!.focused("A")
    online = true
    await returned({ sessionId: "B", transitionId: "b" })
    await poll()
    expect(host.actions.some(action => action.startsWith("prompt"))).toBe(false)
  })

  it.each(["focus", "new-return"] as const)("honors a %s event during the final recovery screen read", async change => {
    let online = false
    const host = fakeHost()
    host.screens.S = ["Offline."]
    const read = host.read
    let reads = 0
    host.read = async (id, lines) => {
      const text = await read(id, lines)
      if (++reads === 3) {
        if (change === "focus") host.handlers!.focused(id)
        else host.handlers!.returned({ sessionId: id, transitionId: "new-return", agent: "Copilot", cwd: "/project", lastBody: null, backgroundWork: false })
      }
      return text
    }
    const { returned } = await start(async packet => packet.networkRecovered ? verdict() : networkWait(), host, { checkConnectivity: async () => online ? "online" : "offline" })
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    online = true
    await poll()
    expect(host.actions.some(action => action.startsWith("prompt"))).toBe(false)
  })

  it("cancels a pending connectivity check when stopped", async () => {
    const { host, returned } = await start(async () => networkWait(), fakeHost(), { checkConnectivity: async () => "offline" })
    host.screens.S = ["Offline."]
    await returned({ sessionId: "S", transitionId: "s" })
    stop!()
    stop = null
    expect(tasks).toHaveLength(0)
  })

  it("P0: discards recovered candidates if stop wins during the fresh session listing", async () => {
    let online = false
    let stopOnList = false
    const host = fakeHost()
    const list = host.list
    host.list = async () => {
      const sessions = await list()
      if (stopOnList) { stop!(); stop = null }
      return sessions
    }
    const judge = vi.fn(async (packet: ReturnPacket) => packet.networkRecovered ? verdict() : networkWait())
    const { returned } = await start(judge, host, { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.S = ["Offline."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    online = true
    stopOnList = true
    await poll()
    expect(judge).toHaveBeenCalledTimes(1)
    expect(host.actions.some(action => /^(prompt|key) /.test(action))).toBe(false)
  })

  it("discards an in-flight probe result and late host events after stop", async () => {
    let release!: (value: "offline") => void
    const held = new Promise<"offline">(resolve => { release = resolve })
    const { host, returned } = await start(async () => networkWait(), fakeHost(), { checkConnectivity: () => held })
    host.screens.S = ["Offline."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    stop!()
    stop = null
    release("offline")
    await returned({ sessionId: "S", transitionId: "s" })
    expect(tasks).toHaveLength(0)
    expect(readReturns(agentRoot)).toHaveLength(1)
  })

  it("stops the recovery batch before a second judgment or input when stopped during the first judgment", async () => {
    let online = false
    let recoveryJudgments = 0
    const { host, returned } = await start(async packet => {
      if (packet.networkRecovered) { recoveryJudgments += 1; stop!(); stop = null; return verdict() }
      return networkWait()
    }, fakeHost(), { checkConnectivity: async () => online ? "online" : "offline" })
    host.screens.A = ["Offline."]
    host.screens.B = ["Offline."]
    await returned({ sessionId: "A", transitionId: "a" })
    await returned({ sessionId: "B", transitionId: "b" })
    await poll()
    online = true
    await poll()
    expect(host.actions.some(action => action.startsWith("prompt"))).toBe(false)
    expect(recoveryJudgments).toBe(1)
    expect(readReturns(agentRoot).find(record => record.transition === "network:1:b")).toMatchObject({ actionBlockReason: "stopped", noticeEligible: false })
  })

  it("retries a failed connectivity check without inventing online evidence", async () => {
    let failed = true
    const { host, returned } = await start(async () => networkWait(), fakeHost(), { checkConnectivity: async () => {
      if (failed) { failed = false; throw new Error("probe unavailable") }
      return "online"
    } })
    host.screens.S = ["Offline."]
    await returned({ sessionId: "S", transitionId: "s" })
    await poll()
    await poll()
    expect(host.actions.some(action => action.startsWith("prompt"))).toBe(false)
  })

  it("does not retain an outdated judgment when a new background return arrived meanwhile", async () => {
    let first = true
    const host = fakeHost()
    host.screens.S = ["Offline."]
    const { returned } = await start(async () => {
      if (first) {
        first = false
        host.handlers!.returned({ sessionId: "S", transitionId: "new", agent: "claude", cwd: null, lastBody: null, backgroundWork: true })
      }
      return networkWait()
    }, host)
    await returned({ sessionId: "S", transitionId: "s" })
    await vi.waitFor(() => expect(readReturns(agentRoot)).toHaveLength(2))
    expect(tasks.filter(task => task.ms === 15_000)).toHaveLength(0)
    expect(host.actions.some(action => action.startsWith("prompt"))).toBe(false)
  })
})

describe("Shepherd sense: letting returns through", () => {
  it("brings gates and deliveries to the Ouro agent with one wake per burst, and logs unclear returns only", async () => {
    const verdicts = [
      verdict({ kind: "gate", reply: null, reason: "It needs Ari's Azure sign-in." }),
      verdict({ kind: "done", reply: null, reason: "Merged and released with proof." }),
      verdict({ kind: "unclear", reply: null, reason: "A plain shell." }),
    ]
    const { host, escalations, wakes, notices, returned } = await start(async () => verdicts.shift()!)
    host.screens.G = [SCREENS.copilotGate]
    host.screens.D = [SCREENS.agencyDone]
    await returned({ sessionId: "G", transitionId: "g", agent: "copilot", cwd: "/Users/a/code/service", title: "Ship service", workspaceTitle: "ouro" })
    await returned({ sessionId: "D", transitionId: "d", agent: null, cwd: null })
    await returned({ sessionId: "X", transitionId: "x" })
    expect(host.actions.filter((action) => !action.startsWith("pace"))).toEqual(["status G needs Ari: It needs Ari's Azure sign-in.", "status D done: Merged and released with proof."])
    expect(escalations).toHaveLength(2)
    expect(escalations[0]).toContain("copilot in service handed control back and Shepherd let it through: it needs Ari.")
    expect(escalations[1]).toContain("A coding agent handed control back and Shepherd let it through: it says the work is done.")
    expect(escalations[1]).toContain("task: ouro-md/toolbar-polish")
    expect(tasks).toHaveLength(1)
    tasks.shift()!.fn()
    await vi.waitFor(() => expect(wakes).toEqual([["g", "d"]]))
    expect(readReturns(agentRoot).map((record) => [record.kind, record.action])).toEqual([["gate", "let_through"], ["done", "let_through"], ["unclear", "let_through"]])
    expect(notices.map((record) => record.kind)).toEqual(["gate", "done", "unclear"])
    expect(notices[0]).toMatchObject({ title: "Ship service", workspaceTitle: "ouro" })
  })

  it("treats a stop with the agent's own background work running as working: no reply, no wake, a status update", async () => {
    const packets: ReturnPacket[] = []
    const verdicts = [
      // The judge read the screen: background subagents are running.
      verdict({ kind: "working", reply: null, reason: "Waiting on two background agents; both PRs are open." }),
      // The host said background work is running: whatever the judge says, it is working and never answered.
      verdict({ kind: "premature", reply: { text: "Keep going." }, reason: "It reported partial progress." }),
      // A gate while background work runs is news for the Ouro agent, queued with no wake.
      verdict({ kind: "gate", reply: null, reason: "It asks Ari to approve the spec while its subagent runs." }),
      // News the judge flagged on its own.
      verdict({ kind: "working", reply: null, reason: "The background test run failed on main.", news: true }),
    ]
    const { host, escalations, wakes, notices, returned } = await start(async (packet) => { packets.push(packet); return verdicts.shift()! })
    host.screens.C = [SCREENS.claudeBackground]
    host.screens.X = [SCREENS.codexBackground]
    await returned({ sessionId: "C", transitionId: "c1", agent: "claude" })
    await returned({ sessionId: "C", transitionId: "c2", agent: "claude", backgroundWork: true, lastBody: "Waiting for 2 background agents." })
    // The same background stop with the same last message is not judged again.
    await returned({ sessionId: "C", transitionId: "c3", agent: "claude", backgroundWork: true, lastBody: "Waiting for 2 background agents." })
    await returned({ sessionId: "X", transitionId: "x1", agent: null, backgroundWork: true })
    await returned({ sessionId: "X", transitionId: "x2", agent: "codex", backgroundWork: true, lastBody: "The suite failed." })
    expect(packets.map((packet) => packet.backgroundWork)).toEqual([null, true, true, true])
    expect(host.actions.filter((action) => action.startsWith("status"))).toEqual([
      "status C claude waiting on its background work: Waiting on two background agents; both PRs are open.",
      "status C claude waiting on its background work: It reported partial progress.",
      "status X agent waiting on its background work: It asks Ari to approve the spec while its subagent runs.",
      "status X codex waiting on its background work: The background test run failed on main.",
    ])
    expect(readReturns(agentRoot).map((record) => [record.kind, record.action, record.reply])).toEqual(Array(5).fill(["working", "let_through", null]))
    expect(readReturns(agentRoot)[2]!.reason).toBe("still waiting on its background work; nothing new since the last judgment")
    expect(escalations).toHaveLength(2)
    expect(escalations[0]).toContain("[Shepherd update]")
    expect(escalations[0]).toContain("A coding agent in app ended its turn while its own background work runs, so it is still working")
    expect(tasks).toHaveLength(0)
    expect(wakes).toEqual([])
    // Background work is not a return: the owner hears only the updates that carry news.
    expect(notices.map((record) => record.transition)).toEqual(["x1", "x2"])
  })

  it("checks a quiet terminal less often after it is judged working or not an agent, and at the normal pace otherwise", async () => {
    const verdicts = [verdict({ kind: "unclear", reply: null }), verdict({ kind: "working", reply: null }), verdict({ kind: "gate", reply: null })]
    const { host, returned } = await start(async () => verdicts.shift()!)
    host.screens.Q = [SCREENS.shell]
    for (const id of ["q1", "q2", "q3"]) await returned({ sessionId: "Q", transitionId: id, agent: null })
    expect(host.actions.filter((action) => action.startsWith("pace"))).toEqual(["pace Q slower", "pace Q slower", "pace Q normal"])
  })

  it("logs a judge failure and a failed send, and keeps going", async () => {
    const results: Array<() => Promise<JudgeResult>> = [async () => { throw new Error("provider down") }, async () => verdict()]
    const host = fakeHost()
    host.prompt = async () => { throw new Error("terminal gone") }
    const { returned, last, notices } = await start(() => results.shift()!(), host)
    await returned({ sessionId: "S1", transitionId: "e1" })
    expect(last()).toMatchObject({ kind: "error", action: "let_through", reason: "provider down" })
    expect(notices.map((record) => record.kind)).toEqual(["error"])
    await returned({ sessionId: "S1", transitionId: "e2" })
    expect(last()).toMatchObject({ kind: "premature", action: "let_through", reason: "It stopped after a plan.; then terminal gone" })
  })

  it("survives a log it cannot write", async () => {
    fs.mkdirSync(path.join(agentRoot, "state", "senses", "shepherd", "returns.jsonl"), { recursive: true })
    const judged = vi.fn(async () => verdict({ kind: "unclear", reply: null }))
    const { host } = await start(judged)
    host.handlers!.returned({ sessionId: "S1", transitionId: "w", agent: null, cwd: null, lastBody: null, backgroundWork: null })
    await vi.waitFor(() => expect(judged).toHaveBeenCalled())
    await new Promise((resolve) => setTimeout(resolve, 20))
  })
})

describe("Shepherd sense: not repeating itself to the owner", () => {
  it("passes the last note to the judge and holds a repeat of the same kind, but not a new kind", async () => {
    const answers: JudgeResult[] = [
      verdict({ kind: "gate", reply: null, reason: "asks Ari to sign off", note: "It wants your sign-off." }),
      verdict({ kind: "gate", reply: null, reason: "still asks Ari to sign off", note: "It still wants your sign-off.", repeat: true }),
      verdict({ kind: "done", reply: null, reason: "Ari signed off", note: "It's finished.", repeat: true }),
    ]
    const judge = vi.fn(async (_packet: ReturnPacket) => answers.shift()!)
    const { host, notices, escalations, returned, last } = await start(judge)
    host.screens.S1 = ["Accept or send back?"]
    await returned({ sessionId: "S1", transitionId: "r1" })
    expect(judge.mock.calls[0]![0].lastNote).toBeUndefined()
    expect(notices.map(record => record.note)).toEqual(["It wants your sign-off."])

    clock += 11 * 60_000
    host.screens.S1 = ["Accept or send back? (still waiting)"]
    await returned({ sessionId: "S1", transitionId: "r2" })
    expect(judge.mock.calls[1]![0].lastNote).toEqual({ text: "It wants your sign-off.", at: "2026-10-10T20:00:00.000Z" })
    expect(last()).toMatchObject({ kind: "gate", noticeSuppressionReason: "repeat", noticeEligible: false })
    expect(notices).toHaveLength(1)
    expect(escalations).toHaveLength(1)

    clock += 60_000
    host.screens.S1 = ["All done."]
    await returned({ sessionId: "S1", transitionId: "r3" })
    expect(notices.map(record => record.note)).toEqual(["It wants your sign-off.", "It's finished."])
  })

  it("forgets what the owner was told once they go to the session or Shepherd answers it, even across a restart", async () => {
    const answers: JudgeResult[] = [
      verdict({ kind: "gate", reply: null, reason: "asks Ari", note: "It wants your call." }),
      verdict({ kind: "gate", reply: null, reason: "asks Ari again", note: "It wants your call again." }),
      verdict({ kind: "gate", reply: null, reason: "asks Ari a third time", note: "Third ask." }),
      verdict(),
      verdict({ kind: "gate", reply: null, reason: "asks Ari once more" }),
    ]
    const judge = vi.fn(async (_packet: ReturnPacket) => answers.shift()!)
    const { host, notices, returned } = await start(judge)
    host.screens.S1 = ["Need your call"]
    await returned({ sessionId: "S1", transitionId: "f1" })
    host.handlers!.focused("S1")
    clock += FOCUS_HOLD_MS + 1_000
    host.screens.S1 = ["Need your call, after Ari looked"]
    await returned({ sessionId: "S1", transitionId: "f2" })
    expect(judge.mock.calls[1]![0].lastNote).toBeUndefined()
    expect(notices.map(record => record.note)).toEqual(["It wants your call.", "It wants your call again."])

    clock += 60_000
    host.screens.S1 = ["Need your call, third"]
    await returned({ sessionId: "S1", transitionId: "f3" })
    expect(judge.mock.calls[2]![0].lastNote?.text).toBe("It wants your call again.")
    clock += 60_000
    host.screens.S1 = [SCREENS.claudePremature]
    await returned({ sessionId: "S1", transitionId: "f4" })
    expect(readReturns(agentRoot).at(-1)).toMatchObject({ action: "respond" })
    stop!()
    stop = null

    clock += 60_000
    const again = await start(judge)
    again.host.screens.S1 = ["Need your call, after Shepherd answered"]
    await again.returned({ sessionId: "S1", transitionId: "f5" })
    expect(judge.mock.calls[4]![0].lastNote).toBeUndefined()
  })

  it("forgets what the owner was told after the repeat window, and remembers it across a restart", async () => {
    const judge = vi.fn(async (_packet: ReturnPacket) => verdict({ kind: "gate", reply: null, reason: "asks Ari" }))
    const first = await start(judge)
    first.host.screens.S1 = ["Need your call"]
    await first.returned({ sessionId: "S1", transitionId: "w1" })
    stop!()
    stop = null

    clock += 60_000
    const second = await start(judge)
    second.host.screens.S1 = ["Need your call again"]
    await second.returned({ sessionId: "S1", transitionId: "w2" })
    // With no note, the judge sees the reason it gave last time.
    expect(judge.mock.calls[1]![0].lastNote).toEqual({ text: "asks Ari", at: "2026-10-10T20:00:00.000Z" })

    clock += REPEAT_WINDOW_MS
    second.host.screens.S1 = ["Need your call, much later"]
    await second.returned({ sessionId: "S1", transitionId: "w3" })
    expect(judge.mock.calls[2]![0].lastNote).toBeUndefined()
  })
})

describe("Shepherd sense: wiring", () => {
  it("refuses to start without a terminal host on this machine", async () => {
    resetRuntimeCredentialConfigCache()
    await expect(startShepherdSenseApp({ agentName: AGENT })).rejects.toThrow("no terminal host is attached on this machine")
  })

  it("defaults to the cmux host and the agent-lane judge", async () => {
    const server = await startFakeCmux({ capability: "v1.t.s" })
    try {
      cacheMachineRuntimeCredentialConfig(AGENT, { cmux: { socketCapability: "v1.t.s", socketPath: server.socketPath } })
      server.respond("system.tree", () => tree([{ id: "SF-1", ref: "surface:1" }]))
      server.respond("surface.read_text", () => ({ text: SCREENS.copilotGate }))
      server.respond("events.stream", () => ackFrame({ resume: { gap: false, latest_seq: 1 } }))
      server.respond("notification.create", () => ({}))
      server.v1(() => "OK")
      mockGetProviderRuntime.mockResolvedValue({ streamTurn: async () => ({ content: `{"kind":"gate","reply":null,"reason":"Needs Ari's sign-in."}` }) })
      const app = await startShepherdSenseApp({ agentName: AGENT, schedule: (fn, ms) => { const timer = setTimeout(fn, ms === 3_000 || ms === 2_000 ? 0 : ms); return () => clearTimeout(timer) } })
      stop = app.stop
      await vi.waitFor(() => expect(server.streamCount()).toBe(1))
      server.push(hookEvent(2, "Stop", { source: "copilot" }))
      await vi.waitFor(() => expect(readReturns(agentRoot).at(-1)).toMatchObject({ host: "cmux", kind: "gate", agent: "copilot" }), { timeout: 2_000 })
      expect(mockGetProviderRuntime).toHaveBeenCalledWith("agent", { agentName: AGENT, agentRoot })
      expect(fs.readdirSync(path.join(agentRoot, "state", "pending", "self", "inner", "dialog")).length).toBe(1)
      await vi.waitFor(() => expect(mockRequestPrivateWake).toHaveBeenCalledWith(AGENT, undefined, expect.objectContaining({ triggerSource: "shepherd" })))
    } finally {
      stop?.()
      stop = null
      await server.close()
    }
  })

  it("reads the owner notice policy from agent.json, and leaves the decision to the agent when it is unset or unreadable", () => {
    expect(noticePolicy(AGENT, agentRoot)).toBe("off")
    const config = { version: 2, enabled: true, humanFacing: { provider: "anthropic", model: "m" }, agentFacing: { provider: "anthropic", model: "m" }, phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] }, senses: { shepherd: { enabled: true } } }
    fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify(config))
    expect(noticePolicy(AGENT, agentRoot)).toBe("off")
    fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify({ ...config, senses: { shepherd: { enabled: true, notify: "needs-me" } } }))
    expect(noticePolicy(AGENT, agentRoot)).toBe("needs-me")
    fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify({ ...config, senses: { shepherd: { enabled: true, notify: "loud" } } }))
    expect(noticePolicy(AGENT, agentRoot)).toBe("off")
  })

  it("names the human from the family friend for this OS user, else any family friend", () => {
    writeFriend("bob.json", { name: "Bob", trustLevel: "family" })
    writeFriend("eve.json", { name: "Eve", trustLevel: "stranger" })
    writeFriend("blank.json", { name: " ", trustLevel: "family" })
    writeFriend("broken.json", { raw: "{" })
    expect(humanName(agentRoot)).toBe("Ari")
    expect(humanName(agentRoot, "someone-else")).toBe("Ari")
    expect(humanName(path.join(home, "none"))).toBe("the human")
  })

  it("keeps a bounded log and reads past a torn line", () => {
    const record: ReturnRecord = { at: "t", host: "cmux", session: "S", transition: "x", agent: null, cwd: null, task: null, kind: "done", action: "let_through", reason: "r", reply: null, latencyMs: null, inputTokens: null }
    expect(readReturns(agentRoot)).toEqual([])
    appendReturn(agentRoot, record)
    fs.appendFileSync(returnsLogPath(agentRoot), "{torn\n")
    appendReturn(agentRoot, { ...record, transition: "y" })
    expect(readReturns(agentRoot).map((entry) => entry.transition)).toEqual(["x", "y"])
    fs.writeFileSync(returnsLogPath(agentRoot), "x".repeat(2 * 1024 * 1024 + 1))
    appendReturn(agentRoot, { ...record, transition: "z" })
    expect(readReturns(agentRoot).map((entry) => entry.transition)).toEqual(["z"])
    expect(fs.existsSync(`${returnsLogPath(agentRoot)}.1`)).toBe(true)
    expect(field(`a\n\tb ${"c".repeat(300)}`, 10)).toBe("a b ccccc…")
    expect(escalationContent({ ...record, kind: "gate", agent: "codex\u0007", cwd: "/x/repo" }, "Ari")).toContain("codex in repo handed control back")
  })

  it("asks the agent to judge whether the human needs a return, respect what they asked not to hear about, and batch", () => {
    const record: ReturnRecord = { at: "t", host: "cmux", session: "S", transition: "x", agent: null, cwd: null, task: null, kind: "done", action: "let_through", reason: "r", reply: null, latencyMs: null, inputTokens: null }
    const content = escalationContent({ ...record, kind: "done" }, "Ari")
    expect(content).toContain("Decide whether Ari needs this now; most returns don't.")
    expect(content).toContain("Routine progress, an agent's internal steps, and anything another agent or the session itself will handle don't need them")
    expect(content).toContain("check get_friend_note for what they've asked not to hear about, and respect it")
    expect(content).toContain("with several returns in one message rather than one each")
    expect(content).toContain("If they reply with a question, answer it in that chat")
    expect(content).not.toContain("if it matters to them")
  })

  it("queues escalations in the private runtime and wakes it, logging a refused or failed wake", async () => {
    queueEscalation(AGENT, "[Shepherd return]", 1_000)
    const dir = path.join(agentRoot, "state", "pending", "self", "inner", "dialog")
    expect(JSON.parse(fs.readFileSync(path.join(dir, fs.readdirSync(dir)[0]!), "utf-8"))).toMatchObject({ from: "shepherd", channel: "shepherd", content: "[Shepherd return]", expiresAt: 1_000 + 30 * 60_000 })

    await wakeForEscalations(AGENT, ["cmux:B:1"])
    expect(mockRequestPrivateWake).toHaveBeenCalledWith(AGENT, undefined, expect.objectContaining({
      reason: "Shepherd return", triggerSource: "shepherd", budgetClass: "interactive",
      originRefs: [{ kind: "shepherd-return", id: "cmux:B:1" }, { kind: "sense", id: "shepherd" }],
    }))
    await wakeForEscalations(AGENT, ["a", "b"])
    expect(mockRequestPrivateWake.mock.calls.at(-1)![2]).toMatchObject({ reason: "2 Shepherd returns" })
    mockRequestPrivateWake.mockResolvedValueOnce({ ok: false, error: "refused" }).mockResolvedValueOnce({ ok: false }).mockRejectedValueOnce(new Error("no daemon"))
    await wakeForEscalations(AGENT, ["c"])
    await wakeForEscalations(AGENT, ["d"])
    await wakeForEscalations(AGENT, ["e"])
    mockRequestPrivateWake.mockResolvedValueOnce(undefined)
    await wakeForEscalations(AGENT, ["f"])
  })

  it("closes the host watch and a pending wake on stop", async () => {
    const { host, returned } = await start(async () => verdict({ kind: "done", reply: null }))
    await returned({ sessionId: "S1", transitionId: "s" })
    expect(tasks).toHaveLength(1)
    stop!()
    stop = null
    expect(tasks).toHaveLength(0)
    expect(host.actions).toContain("closed")
  })
})

describe("Shepherd sense: the direct owner notice", () => {
  it("with notify every, queues a notice for each judged return and names sessions from the host's list", async () => {
    fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify({ version: 2, enabled: true, humanFacing: { provider: "anthropic", model: "m" }, agentFacing: { provider: "anthropic", model: "m" }, phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] }, senses: { shepherd: { enabled: true, notify: "every" } } }))
    const host = fakeHost()
    host.screens.S1 = [SCREENS.claudePremature]
    const list = vi.spyOn(host, "list")
    const app = await startShepherdSenseApp({ agentName: AGENT, now: () => clock, createHost: () => host, judge: async () => verdict(), escalate: () => undefined, wake: async () => undefined, schedule, feedbackWorker: idleFeedbackWorker })
    stop = app.stop
    host.handlers!.returned({ transitionId: "n1", sessionId: "S1", agent: "claude", cwd: "/Users/a/code/app", lastBody: null, backgroundWork: null })
    await vi.waitFor(() => expect(readReturns(agentRoot).some((record) => record.transition === "n1")).toBe(true))
    const notice = tasks.find((task) => task.ms === 5_000)!
    list.mockClear()
    notice.fn()
    // The only family friend has no Teams identity, so nothing is sent; the notifier still asked the host for names.
    await vi.waitFor(() => expect(list).toHaveBeenCalledTimes(1))
  })
})
