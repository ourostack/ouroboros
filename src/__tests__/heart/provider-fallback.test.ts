import { mkdtempSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const mockEmitNervesEvent = vi.hoisted(() => vi.fn())
vi.mock("../../nerves/runtime", async (importOriginal) => {
  const runtime = await importOriginal<typeof import("../../nerves/runtime")>()
  return {
    ...runtime,
    emitNervesEvent: (event: import("../../nerves/runtime").NervesEvent) => {
      mockEmitNervesEvent(event)
      runtime.emitNervesEvent(event)
    },
  }
})

const mockTellOwner = vi.hoisted(() => vi.fn())
vi.mock("../../heart/sync", () => ({
  tellOwner: (...args: unknown[]) => mockTellOwner(...args),
}))

import {
  chainMayRecoverSoon,
  coolDownProviderEntry,
  fallsBackOn,
  firstReadyChainIndex,
  nextReadyChainIndex,
  noteProviderChainFailed,
  noteProviderServed,
  providerCooldownUntil,
  providerFallbackChain,
  setProviderFallbackOwnerNotifier,
} from "../../heart/provider-fallback"

function emitTestEvent(testName: string): void {
  mockEmitNervesEvent({ component: "test", event: "test.case", message: testName, meta: {} })
}

const OPUS = { provider: "anthropic" as const, model: "claude-opus-5-5" }
const SONNET = { provider: "anthropic" as const, model: "claude-sonnet-5-5" }
const MINIMAX = { provider: "minimax" as const, model: "MiniMax-M3" }
const NOW = Date.parse("2026-11-15T12:00:00.000Z")
const DAY = 24 * 60 * 60_000

function newBundle(): string {
  return mkdtempSync(join(tmpdir(), "fallback-"))
}

function httpError(message: string, status?: number, headers?: Record<string, string>): Error {
  return Object.assign(new Error(message), status === undefined ? {} : { status }, headers ? { headers } : {})
}

describe("provider fallback chain", () => {
  let agentRoot: string
  beforeEach(() => {
    mockEmitNervesEvent.mockClear()
    mockTellOwner.mockClear()
    agentRoot = newBundle()
  })
  afterEach(() => {
    setProviderFallbackOwnerNotifier(null)
  })

  it("has no chain unless agent.json opts in with providerFallback", () => {
    emitTestEvent("no chain without opt-in")
    expect(providerFallbackChain({ humanFacing: OPUS, agentFacing: SONNET }, "outward")).toEqual([])
    expect(providerFallbackChain({ humanFacing: OPUS, agentFacing: SONNET, providerFallback: [] }, "outward")).toEqual([])
  })

  it("orders the lane's own model, then the other lane, then the fallbacks, without repeats", () => {
    emitTestEvent("chain order")
    const config = { humanFacing: OPUS, agentFacing: SONNET, providerFallback: [MINIMAX, OPUS, MINIMAX] }
    expect(providerFallbackChain(config, "outward")).toEqual([OPUS, SONNET, MINIMAX])
    expect(providerFallbackChain(config, "inner")).toEqual([SONNET, OPUS, MINIMAX])
    expect(providerFallbackChain({ humanFacing: OPUS, agentFacing: OPUS, providerFallback: [MINIMAX] }, "inner")).toEqual([OPUS, MINIMAX])
  })

  it("falls back on errors the agent cannot fix, not on unknown errors", () => {
    emitTestEvent("fallback classifications")
    for (const classification of ["auth-failure", "usage-limit", "rate-limit", "server-error", "network-error"] as const) {
      expect(fallsBackOn(classification)).toBe(true)
    }
    expect(fallsBackOn("unknown")).toBe(false)
  })

  it("cools entries down by Retry-After, an hour for credit or auth, five minutes otherwise", () => {
    emitTestEvent("cooldown durations")
    expect(providerCooldownUntil("rate-limit", httpError("slow down", 429, { "retry-after": "30" }), NOW)).toBe(NOW + 30_000)
    const headers = new Headers({ "retry-after": "90" })
    expect(providerCooldownUntil("server-error", Object.assign(new Error("overloaded"), { status: 529, headers }), NOW)).toBe(NOW + 90_000)
    expect(providerCooldownUntil("usage-limit", httpError("Your credit balance is too low", 400), NOW)).toBe(NOW + 60 * 60_000)
    expect(providerCooldownUntil("auth-failure", httpError("invalid x-api-key", 401), NOW)).toBe(NOW + 60 * 60_000)
    expect(providerCooldownUntil("rate-limit", httpError("slow down", 429, { "retry-after": "soon" }), NOW)).toBe(NOW + 5 * 60_000)
    expect(providerCooldownUntil("network-error", new Error("fetch failed"), NOW)).toBe(NOW + 5 * 60_000)
  })

  it("benches the whole provider for credit and auth, only the model for throttles and outages", () => {
    emitTestEvent("cooldown scope")
    const chain = [OPUS, SONNET, MINIMAX]
    const owner = { agentRoot, agentName: "a", lane: "outward" as const, index: 0 }
    coolDownProviderEntry(agentRoot, OPUS, "server-error", httpError("overloaded", 529), NOW)
    expect(firstReadyChainIndex(agentRoot, chain, NOW + 1000)).toBe(1)
    expect(firstReadyChainIndex(agentRoot, chain, NOW + 5 * 60_000)).toBe(0)

    coolDownProviderEntry(agentRoot, OPUS, "usage-limit", httpError("Your credit balance is too low", 400), NOW)
    expect(firstReadyChainIndex(agentRoot, chain, NOW + 1000)).toBe(2)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "engine.provider_cooldown",
      meta: expect.objectContaining({ provider: "anthropic", model: "claude-opus-5-5", classification: "usage-limit", scope: "provider" }),
    }))

    noteProviderServed({ ...owner, chain: [SONNET, OPUS], now: NOW + 1000 })
    // Opus's own outage cooldown is separate from the account-wide one.
    expect(firstReadyChainIndex(agentRoot, chain, NOW + 1000)).toBe(1)
    noteProviderServed({ ...owner, chain, now: NOW + 1000 })
    expect(firstReadyChainIndex(agentRoot, chain, NOW + 1000)).toBe(0)
  })

  it("starts each turn on the first entry that is not cooling down, and the primary when all are", () => {
    emitTestEvent("first ready entry")
    const chain = [OPUS, SONNET, MINIMAX]
    expect(firstReadyChainIndex(agentRoot, chain, NOW)).toBe(0)
    coolDownProviderEntry(agentRoot, OPUS, "usage-limit", new Error("credit balance is too low"), NOW)
    expect(firstReadyChainIndex(agentRoot, chain, NOW + 1)).toBe(2)
    coolDownProviderEntry(agentRoot, MINIMAX, "rate-limit", new Error("429"), NOW)
    expect(firstReadyChainIndex(agentRoot, chain, NOW + 1)).toBe(0)
  })

  it("finds the next entry after the current one, skipping entries that are cooling down", () => {
    emitTestEvent("next ready entry")
    const chain = [OPUS, SONNET, MINIMAX]
    expect(nextReadyChainIndex(agentRoot, chain, 0, NOW)).toBe(1)
    coolDownProviderEntry(agentRoot, SONNET, "rate-limit", httpError("429", 429, { "retry-after": "30" }), NOW)
    coolDownProviderEntry(agentRoot, SONNET, "rate-limit", httpError("429", 429, { "retry-after": "10" }), NOW + 1)
    coolDownProviderEntry(agentRoot, SONNET, "server-error", new Error("late failure"), NOW - 1)
    expect(nextReadyChainIndex(agentRoot, chain, 0, NOW + 29_999)).toBe(2)
    expect(nextReadyChainIndex(agentRoot, chain, 0, NOW + 30_000)).toBe(1)
    expect(nextReadyChainIndex(agentRoot, chain, 2, NOW + 1)).toBeNull()
  })

  it("records who served each turn and tells the owner once when the backup takes over", async () => {
    emitTestEvent("served and notice")
    const notices: Array<{ noticeId: string; text: string }> = []
    setProviderFallbackOwnerNotifier((_root, _agent, notice) => { notices.push(notice) })
    const chain = [OPUS, SONNET, MINIMAX]
    const owner = { agentName: "sanctuary", agentRoot }

    noteProviderServed({ ...owner, lane: "outward", chain, index: 0, now: NOW })
    expect(notices).toEqual([])
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "engine.provider_served",
      meta: expect.objectContaining({ provider: "anthropic", model: "claude-opus-5-5", lane: "outward", fallback: false }),
    }))

    coolDownProviderEntry(agentRoot, OPUS, "usage-limit", new Error("credit balance is too low"), NOW)
    noteProviderServed({ ...owner, lane: "outward", chain, index: 2, now: NOW + 1 })
    noteProviderServed({ ...owner, lane: "inner", chain: [SONNET, OPUS, MINIMAX], index: 2, now: NOW + 2 })
    expect(notices).toHaveLength(1)
    expect(notices[0].noticeId).toBe(`provider-fallback:sanctuary:${NOW + 1}`)
    expect(notices[0].text).toContain("Claude")
    expect(notices[0].text).toContain("MiniMax (MiniMax-M3)")
    expect(notices[0].text).toContain("out of credit")
    expect(notices[0].text).not.toMatch(/switch to/i)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "engine.provider_served",
      meta: expect.objectContaining({ provider: "minimax", fallback: true, primaryProvider: "anthropic" }),
    }))

    // The primary comes back: the episode ends quietly.
    noteProviderServed({ ...owner, lane: "outward", chain, index: 0, now: NOW + 3 })
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "engine.provider_fallback_recovered" }))
    expect(notices).toHaveLength(1)

    // A second outage the same day stays quiet; one a day later is told again.
    coolDownProviderEntry(agentRoot, OPUS, "usage-limit", new Error("credit"), NOW + 60_000)
    noteProviderServed({ ...owner, lane: "outward", chain, index: 2, now: NOW + 60_000 })
    expect(notices).toHaveLength(1)
    noteProviderServed({ ...owner, lane: "outward", chain, index: 0, now: NOW + 60_001 })
    coolDownProviderEntry(agentRoot, OPUS, "server-error", new Error("503"), NOW + DAY)
    noteProviderServed({ ...owner, lane: "outward", chain, index: 1, now: NOW + 25 * 60 * 60_000 })
    expect(notices).toHaveLength(2)
    expect(notices[1].text).toContain("a provider problem")
  })

  it("says what is known about the way back, and promises a return only when waiting can bring one", () => {
    emitTestEvent("way back")
    const told = (classification: "usage-limit" | "auth-failure" | "server-error"): string => {
      const agentRoot = newBundle()
      const notices: string[] = []
      setProviderFallbackOwnerNotifier((_root, _agent, notice) => { notices.push(notice.text) })
      coolDownProviderEntry(agentRoot, OPUS, classification, new Error("x"), NOW)
      noteProviderServed({ agentName: "a", agentRoot, lane: "outward", chain: [OPUS, MINIMAX], index: 1, now: NOW + 1 })
      return notices[0]
    }
    expect(told("usage-limit")).toContain("I can't see whether Claude will get more credit.")
    expect(told("auth-failure")).toContain("until Claude accepts the key again or gets a new one")
    for (const text of [told("usage-limit"), told("auth-failure")]) expect(text).not.toMatch(/nothing for you to do|once it recovers/i)
    expect(told("server-error")).toContain("Nothing for you to do: I'll move back by myself once it recovers.")
  })

  it("tells the owner once a day that nothing can answer when credit or a key is why", () => {
    emitTestEvent("chain failed")
    const notices: Array<{ noticeId: string; text: string }> = []
    setProviderFallbackOwnerNotifier((_root, _agent, notice) => { notices.push(notice) })
    const input = { agentName: "a", agentRoot, chain: [OPUS, SONNET, MINIMAX] }

    // Outages pass by themselves.
    coolDownProviderEntry(agentRoot, MINIMAX, "server-error", new Error("503"), NOW)
    noteProviderChainFailed({ ...input, now: NOW + 1 })
    expect(notices).toEqual([])

    coolDownProviderEntry(agentRoot, OPUS, "usage-limit", new Error("credit"), NOW)
    noteProviderChainFailed({ ...input, now: NOW + 2 })
    noteProviderChainFailed({ ...input, now: NOW + 3 })
    expect(notices).toEqual([{
      noticeId: `provider-chain-failed:a:${NOW + 2}`,
      text: "I can't answer anyone right now: Claude is out of credit or over its usage limit, and MiniMax is having an outage. I keep trying, and I answer again as soon as one of them does.",
    }])

    expect(mockEmitNervesEvent).toHaveBeenLastCalledWith(expect.objectContaining({ meta: expect.objectContaining({ ownerTold: false }) }))
    const later = NOW + DAY + 2
    coolDownProviderEntry(agentRoot, OPUS, "usage-limit", new Error("credit"), later - 1)
    noteProviderChainFailed({ ...input, now: later - 1 })
    expect(notices).toHaveLength(1)
    noteProviderChainFailed({ ...input, now: later })
    expect(notices).toHaveLength(2)
  })

  it("rearms only after the failed primary answers, not on expiry, an older turn, or another lane's success", () => {
    emitTestEvent("real recovery")
    const inbox: string[] = []
    setProviderFallbackOwnerNotifier((_root, _agent, notice) => { inbox.push(notice.text) })
    const input = { agentRoot, agentName: "a", lane: "outward" as const, chain: [OPUS, MINIMAX] }
    const outage = (now: number) => {
      coolDownProviderEntry(agentRoot, OPUS, "usage-limit", new Error("credit"), now)
      noteProviderServed({ ...input, index: 1, now: now + 1 })
    }
    outage(NOW)
    // A turn with an explicit runtime override isn't a probe of the configured primary.
    noteProviderServed({ ...input, chain: [OPUS], index: 0, now: NOW + 1 })
    noteProviderServed({ ...input, lane: "inner", chain: [MINIMAX, OPUS], index: 0, now: NOW + 2 })
    outage(NOW + DAY)
    noteProviderServed({ ...input, index: 0, now: NOW + DAY - 1 })
    expect(firstReadyChainIndex(agentRoot, input.chain, NOW + DAY + 2)).toBe(1)
    outage(NOW + 2 * DAY)
    expect(inbox).toHaveLength(1)
    noteProviderServed({ ...input, index: 0, now: NOW + 2 * DAY + 60 * 60_000 })
    // The backup selected before recovery finishes late. It isn't another outage.
    noteProviderServed({ ...input, index: 1, now: NOW + 2 * DAY + 60 * 60_000 + 1 })
    expect(inbox).toHaveLength(1)
    outage(NOW + 3 * DAY)
    expect(inbox).toHaveLength(2)
    noteProviderServed({ ...input, index: 0, now: NOW + 3 * DAY + 60 * 60_000 })
    outage(NOW + 3 * DAY + 2 * 60 * 60_000)
    expect(inbox).toHaveLength(2)
    outage(NOW + 4 * DAY)
    expect(inbox).toHaveLength(3)
  })

  it("does not require a retired primary to recover before warning about its replacement", () => {
    const inbox: string[] = []
    setProviderFallbackOwnerNotifier((_root, _agent, notice) => { inbox.push(notice.text) })
    const input = { agentRoot, agentName: "a", lane: "outward" as const, index: 1 }
    coolDownProviderEntry(agentRoot, OPUS, "usage-limit", new Error("credit"), NOW)
    noteProviderServed({ ...input, chain: [OPUS, MINIMAX], now: NOW })
    coolDownProviderEntry(agentRoot, MINIMAX, "auth-failure", new Error("key"), NOW + DAY)
    noteProviderServed({ ...input, chain: [MINIMAX, SONNET], now: NOW + DAY })
    expect(inbox).toEqual([expect.stringContaining("Claude is out of credit"), expect.stringContaining("MiniMax is rejecting its key")])
  })

  it("retries a failed delivery without discarding a newer claim", async () => {
    const input = { agentRoot, agentName: "a", chain: [OPUS, MINIMAX] }
    const inbox: string[] = []
    const failure = Promise.withResolvers<void>()
    setProviderFallbackOwnerNotifier(() => failure.promise)
    coolDownProviderEntry(agentRoot, OPUS, "usage-limit", new Error("credit"), NOW)
    const pending = noteProviderChainFailed({ ...input, now: NOW })
    setProviderFallbackOwnerNotifier((_root, _agent, notice) => { inbox.push(notice.text) })
    coolDownProviderEntry(agentRoot, OPUS, "usage-limit", new Error("credit"), NOW + DAY)
    await noteProviderChainFailed({ ...input, now: NOW + DAY })
    failure.reject(new Error("old transport failed"))
    await pending
    await noteProviderChainFailed({ ...input, now: NOW + DAY + 1 })
    expect(inbox).toHaveLength(1)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "engine.provider_notice_failed" }))
  })

  it("isolates the same provider's cooldowns and both owner notices by bundle", () => {
    emitTestEvent("agent isolation")
    const inbox: string[] = []
    setProviderFallbackOwnerNotifier((_root, agent) => { inbox.push(agent) })
    for (const agentName of ["one", "two"]) {
      const input = { agentName, agentRoot: newBundle(), chain: [OPUS, MINIMAX], now: NOW }
      expect(firstReadyChainIndex(input.agentRoot, input.chain, NOW)).toBe(0)
      coolDownProviderEntry(input.agentRoot, OPUS, "usage-limit", new Error("credit"), NOW)
      noteProviderServed({ ...input, lane: "outward", index: 1 })
      coolDownProviderEntry(input.agentRoot, MINIMAX, "auth-failure", new Error("key"), NOW)
      noteProviderChainFailed(input)
    }
    expect(inbox).toEqual(["one", "one", "two", "two"])
  })

  it("reports inaccessible state without dropping the turn or sending an unclaimed notice", async () => {
    emitTestEvent("unavailable state")
    writeFileSync(join(agentRoot, "state"), "not a directory")
    const input = { agentRoot, agentName: "a", chain: [OPUS, MINIMAX] }
    expect(firstReadyChainIndex(agentRoot, input.chain)).toBe(0)
    expect(nextReadyChainIndex(agentRoot, input.chain, 0)).toBe(1)
    expect(chainMayRecoverSoon(agentRoot, input.chain)).toBe(true)
    await noteProviderServed({ ...input, lane: "outward", index: 0 })
    await noteProviderServed({ ...input, lane: "outward", index: 1 })
    await noteProviderChainFailed(input)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "engine.provider_fallback_state_error" }))
    expect(mockTellOwner).not.toHaveBeenCalled()
  })

  it("uses the shared owner notice path by default", async () => {
    emitTestEvent("default notifier")
    const input = { agentName: "sanctuary", agentRoot, lane: "outward" as const, chain: [OPUS, MINIMAX], index: 1 }
    coolDownProviderEntry(agentRoot, OPUS, "usage-limit", new Error("credit"))
    mockTellOwner.mockResolvedValueOnce(false).mockResolvedValueOnce(true)
    await noteProviderServed(input)
    await noteProviderServed(input)
    await noteProviderServed(input)
    expect(mockTellOwner).toHaveBeenCalledTimes(2)
    expect(mockTellOwner).toHaveBeenCalledWith(agentRoot, "sanctuary", expect.objectContaining({ noticeId: expect.stringMatching(/^provider-fallback:sanctuary:\d+$/) }))
  })

  it("names unfamiliar providers by their id", () => {
    emitTestEvent("provider labels")
    const notices: Array<{ text: string }> = []
    setProviderFallbackOwnerNotifier((_root, _agent, notice) => { notices.push(notice) })
    coolDownProviderEntry(agentRoot, { provider: "azure", model: "gpt" }, "server-error", new Error("503"), NOW)
    noteProviderServed({ agentName: "a", agentRoot, lane: "outward", chain: [{ provider: "azure", model: "gpt" }, { provider: "github-copilot", model: "" }], index: 1, now: NOW })
    expect(notices[0].text).toContain("azure")
    expect(notices[0].text).toContain("having an outage")
    expect(notices[0].text).toContain("github-copilot as a backup")
  })
})
