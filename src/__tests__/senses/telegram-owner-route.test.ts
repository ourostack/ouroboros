import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import * as http from "node:http"
import { describe, expect, it, vi } from "vitest"

const loadSelfA2AIdentity = vi.hoisted(() => vi.fn(async () => ({ did: "did:key:z6MkButler" })))
vi.mock("../../a2a/identity", async (importOriginal) => ({ ...await importOriginal<typeof import("../../a2a/identity")>(), loadSelfA2AIdentity }))

import { normalizeSenses } from "../../heart/identity"
import { loadProduct } from "../../heart/product/active"
import {
  OWNER_ROUTE_RETRY_FIRST_MS,
  OWNER_ROUTE_RETRY_MAX_MS,
  OWNER_ROUTE_SEND_TIMEOUT_MS,
  createA2AOwnerRoute,
  formatOwnerRouteMessage,
  ownerRouteDedupeKey,
  ownerRouteForAgent,
  ownerRouteItem,
  ownerRouteBackText,
  ownerRouteDownText,
  ownerRouteFallbackPrefix,
  ownerRouteRetry,
  ownerRoutePeerForAgent, ownerRouteWords,
} from "../../senses/telegram-owner-route"

const SLUGGER_DID = "did:key:z6MkppLXDVabJRdmx5bFg1W8SKxMLwbccrxW8Y5PhYmKkGKt"
const CARD_URL = "http://100.99.143.43:18921/.well-known/agent-card.json"

const WORDS = { name: "the Butler", from: "the Butler (Ada's house server)", owner: "Ada", why: "it is about the house, and the Butler reports to the owner", peer: "Slugger", keyPrefix: "butler" }

describe("the names the owner route uses", () => {
  it("come from the agent's own name when no product introduces it and no peer is named", () => {
    expect(ownerRouteWords("scout")).toEqual({ name: "scout", from: "scout", owner: "the owner", peer: "your main agent", keyPrefix: "scout" })
    // The agent reads the result, so an unnamed peer isn't "your" main agent there.
    expect(ownerRoutePeerForAgent(ownerRouteWords("scout").peer)).toBe("the owner's main agent")
    expect(ownerRoutePeerForAgent(ownerRouteWords("scout", "Maple").peer)).toBe("Maple, the owner's main agent")
  })

  it("come from the product, whose id keeps the dedupe keys the same under either name", () => {
    loadProduct("/opt/example/dist/product.js", () => ({ product: { seamVersion: 1, id: "example", agents: ["scout", "former"], senses: { telegram: { needsMachineConfig: false, readiness: () => ({ configured: true, detail: "" }), repairHint: () => "", introduction: (agent: string) => ({ name: "the Scout", from: `the Scout (${agent})`, owner: "Ada", why: "it is hers" }) } } } }))
    try {
      expect(ownerRouteWords("former", "Slugger")).toEqual({ name: "the Scout", from: "the Scout (former)", owner: "Ada", why: "it is hers", peer: "Slugger", keyPrefix: "example" })
    } finally {
      loadProduct(undefined)
    }
  })
})

describe("senses.telegram.ownerNoticesTo in agent.json", () => {
  it("keeps a peer named by card URL and DID", () => {
    expect(normalizeSenses({ telegram: { enabled: true, ownerNoticesTo: { cardUrl: CARD_URL, did: SLUGGER_DID } } }, "/t/agent.json").telegram)
      .toEqual({ enabled: true, ownerNoticesTo: { cardUrl: CARD_URL, did: SLUGGER_DID } })
    expect(normalizeSenses({ telegram: { enabled: true } }, "/t/agent.json").telegram).toEqual({ enabled: true })
    expect(normalizeSenses({ telegram: { enabled: true, ownerNoticesTo: { cardUrl: CARD_URL, did: SLUGGER_DID, name: " Slugger " } } }, "/t/agent.json").telegram)
      .toEqual({ enabled: true, ownerNoticesTo: { cardUrl: CARD_URL, did: SLUGGER_DID, name: "Slugger" } })
    for (const name of ["", " ", 7, "two\nlines"]) {
      expect(() => normalizeSenses({ telegram: { enabled: true, ownerNoticesTo: { cardUrl: CARD_URL, did: SLUGGER_DID, name } } }, "/t/agent.json")).toThrow("senses.telegram.ownerNoticesTo.name must be a one-line name")
    }
  })

  it("refuses a peer that is not an object, an address that is not http(s), or a DID that is not did:key", () => {
    expect(() => normalizeSenses({ telegram: { enabled: true, ownerNoticesTo: "slugger" } }, "/t/agent.json")).toThrow("senses.telegram.ownerNoticesTo must be { cardUrl, did, name? }")
    expect(() => normalizeSenses({ telegram: { enabled: true, ownerNoticesTo: { cardUrl: "file:///x", did: SLUGGER_DID } } }, "/t/agent.json")).toThrow("senses.telegram.ownerNoticesTo.cardUrl must be an http or https URL")
    expect(() => normalizeSenses({ telegram: { enabled: true, ownerNoticesTo: { cardUrl: "not a url", did: SLUGGER_DID } } }, "/t/agent.json")).toThrow("senses.telegram.ownerNoticesTo.cardUrl must be an http or https URL")
    expect(() => normalizeSenses({ telegram: { enabled: true, ownerNoticesTo: { cardUrl: 7, did: SLUGGER_DID } } }, "/t/agent.json")).toThrow("senses.telegram.ownerNoticesTo.cardUrl must be an http or https URL")
    expect(() => normalizeSenses({ telegram: { enabled: true, ownerNoticesTo: { cardUrl: CARD_URL, did: "slugger" } } }, "/t/agent.json")).toThrow("senses.telegram.ownerNoticesTo.did must be a did:key")
  })
})

describe("what Slugger is told", () => {
  it("keeps one dedupe key per condition, so a re-fire updates Slugger's item", () => {
    expect(ownerRouteDedupeKey("external-event:[\"sanctuary-health\",\"container:plex\",3]", "x", "butler")).toBe("butler-sanctuary-health-container-plex")
    expect(ownerRouteDedupeKey("external-event:[\"sanctuary-health\",\"container:plex\",4]", "y", "butler")).toBe("butler-sanctuary-health-container-plex")
    expect(ownerRouteDedupeKey("owner-notice:failure-fixed:Report 7", "x", "butler")).toBe("butler-failure-fixed-report-7")
    expect(ownerRouteDedupeKey("proactive:4f1d", "Disk is full", "butler")).toBe(ownerRouteDedupeKey("proactive:9a9a", "Disk is full", "butler"))
    expect(ownerRouteDedupeKey("proactive:4f1d", "Disk is full", "butler")).toMatch(/^butler-proactive-[0-9a-f]{12}$/u)
    expect(ownerRouteDedupeKey("external-event:not json", "x", "butler")).toBe("butler-external-event-not-json")
    // An approval or admission id never reaches the peer (security review H2), and the same id keeps its key.
    expect(ownerRouteDedupeKey("approval:restart-1:prompt", "x", "butler")).toBe("butler-approval-c4d7bee81059802e-prompt")
    expect(ownerRouteDedupeKey("approval:restart-1:prompt", "y", "butler")).toBe(ownerRouteDedupeKey("approval:restart-1:prompt", "x", "butler"))
    expect(ownerRouteDedupeKey("owner-card:adm-9", "x", "butler")).toBe("butler-owner-card-e2811ba6f5f75a27")
    expect(ownerRouteDedupeKey("owner-card:adm-9", "x", "butler")).not.toContain("adm-9")
    expect(ownerRouteDedupeKey("held-batch:x".repeat(40), "x", "butler").length).toBeLessThanOrEqual(120)
  })

  it("writes the message in Slugger's intake format", () => {
    const item = ownerRouteItem("owner-notice:failure-fixed:7", "Plex is back up.\nIt restarted twice.", false, "butler")
    expect(item).toEqual({ key: "owner-notice:failure-fixed:7", text: "Plex is back up.\nIt restarted twice.", critical: false, dedupeKey: "butler-failure-fixed-7" })
    expect(formatOwnerRouteMessage(item, WORDS)).toBe([
      "from: the Butler (Ada's house server)",
      "ask: Plex is back up.",
      "why only Ada: it is about the house, and the Butler reports to the owner",
      "steps: Plex is back up.\nIt restarted twice.",
      "deadline: none",
      "dedupe key: butler-failure-fixed-7",
    ].join("\n"))
    expect(formatOwnerRouteMessage({ ...item, critical: true }, WORDS).split("\n")[1]).toBe("critical: yes")
    expect(formatOwnerRouteMessage({ ...item, text: `${"a".repeat(300)}` }, WORDS).split("\n")[1]).toBe(`ask: ${"a".repeat(199)}…`)
  })

  it("gives a message's own reason before the product's, and none when there is none", () => {
    const item = ownerRouteItem("owner-notice:two-versions", "Which cut should I keep?", false, "butler")
    expect(formatOwnerRouteMessage({ ...item, why: "both play, so it's a matter of taste" }, WORDS)).toContain("\nwhy only Ada: both play, so it's a matter of taste\n")
    expect(formatOwnerRouteMessage(item, { ...WORDS, why: undefined })).toBe([
      "from: the Butler (Ada's house server)",
      "ask: Which cut should I keep?",
      "steps: Which cut should I keep?",
      "deadline: none",
      "dedupe key: butler-two-versions",
    ].join("\n"))
  })

  it("says plainly when it falls back to Telegram", () => {
    expect(ownerRouteFallbackPrefix("Slugger")).toBe("Slugger can't be reached, so this comes to you directly.")
    expect(ownerRouteFallbackPrefix("your main agent")).toBe("Your main agent can't be reached, so this comes to you directly.")
    expect(ownerRouteDownText("Slugger")).toBe("Slugger has been unreachable for 15 min, so agents can't reach you that way.")
    expect(ownerRouteBackText("Slugger")).toBe("Slugger is reachable again, so agents can reach you that way as before.")
  })
})

describe("createA2AOwnerRoute", () => {
  const identity = { did: "did:key:z6MkButler" } as never
  const card = (did: string) => ({ name: "slugger", url: "http://100.99.143.43:18921/a2a", did })

  it("delivers a sealed message to the pinned peer", async () => {
    const send = vi.fn(async () => ({ text: "noted", conversationId: "c", taskId: "t", peerDid: SLUGGER_DID, peerName: "slugger" }))
    const route = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard: async () => card(SLUGGER_DID) as never, send })
    const item = ownerRouteItem("proactive:1", "hello", false, "butler")
    await expect(route(item)).resolves.toEqual({ status: "delivered" })
    expect(send).toHaveBeenCalledWith({ cardUrl: CARD_URL, text: formatOwnerRouteMessage(item, WORDS), identity, signal: expect.any(AbortSignal) })
  })

  it("hands the peer's harness a relay request instead of the text, and sends no text with it", async () => {
    const send = vi.fn()
    const sendRequest = vi.fn(async () => undefined)
    const route = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard: async () => card(SLUGGER_DID) as never, send, sendRequest })
    const approvalRequest = { relayToken: "r".repeat(43), code: "K7Q2", actionLine: "Restart plex?", decisions: ["deny"] as ["deny"], expiresAt: "2026-11-23T01:45:00.000Z" }
    await expect(route({ ...ownerRouteItem("approval:a1:prompt", "Restart plex?", true, "butler"), approvalRequest })).resolves.toEqual({ status: "delivered" })
    expect(sendRequest).toHaveBeenCalledWith({ cardUrl: CARD_URL, peerDid: SLUGGER_DID, payload: approvalRequest, identity, signal: expect.any(AbortSignal) })
    expect(send).not.toHaveBeenCalled()
  })

  it("gives up on a peer that hangs, so the card still goes inside its window", async () => {
    const sendRequest = vi.fn(({ signal }: { signal?: AbortSignal }) => new Promise<void>((_, reject) => signal!.addEventListener("abort", () => reject(signal!.reason))))
    const route = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard: async () => card(SLUGGER_DID) as never, sendRequest: sendRequest as never, timeoutMs: 20 })
    const approvalRequest = { relayToken: "r".repeat(43), code: "K7Q2", actionLine: "Restart plex?", decisions: ["deny"] as ["deny"], expiresAt: "2026-11-23T01:45:00.000Z" }
    const outcome = await route({ ...ownerRouteItem("approval:a1:prompt", "Restart plex?", true, "butler"), approvalRequest })
    expect(outcome.status).toBe("unreachable")
    expect(OWNER_ROUTE_SEND_TIMEOUT_MS).toBe(15_000)
  })

  it("passes the deadline to the card check and names its pinned peer", async () => {
    const fetchCard = vi.fn(async () => card(SLUGGER_DID) as never)
    const route = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard, send: vi.fn(async () => ({}) as never) })
    expect(route.peerDid).toBe(SLUGGER_DID)
    await route(ownerRouteItem("proactive:1", "hello", false, "butler"))
    expect(fetchCard).toHaveBeenCalledWith(CARD_URL, undefined, expect.any(AbortSignal))
  })

  it("reports a peer that won't take the relay request as unreachable, so Ari gets the card with a sound", async () => {
    const sendRequest = vi.fn(async () => { throw new Error("the peer didn't take the approval request: hi") })
    const route = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard: async () => card(SLUGGER_DID) as never, send: vi.fn(), sendRequest })
    const approvalRequest = { relayToken: "r".repeat(43), code: "K7Q2", actionLine: "Restart plex?", decisions: ["deny"] as ["deny"], expiresAt: "2026-11-23T01:45:00.000Z" }
    await expect(route({ ...ownerRouteItem("approval:a1:prompt", "Restart plex?", true, "butler"), approvalRequest })).resolves.toEqual({ status: "unreachable", detail: "the peer didn't take the approval request: hi" })
  })

  it("refuses a card at that address that serves another DID", async () => {
    const send = vi.fn()
    const route = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard: async () => card("did:key:z6MkOther") as never, send })
    await expect(route(ownerRouteItem("proactive:1", "hello", false, "butler"))).resolves.toEqual({ status: "unreachable", detail: `the card at ${CARD_URL} serves did:key:z6MkOther, not the pinned ${SLUGGER_DID}` })
    expect(send).not.toHaveBeenCalled()
  })

  it("refuses a card that serves no DID", async () => {
    const route = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard: async () => ({ name: "slugger", url: "http://x/a2a" }) as never, send: vi.fn() })
    await expect(route(ownerRouteItem("proactive:1", "hello", false, "butler"))).resolves.toEqual({ status: "unreachable", detail: `the card at ${CARD_URL} serves undefined, not the pinned ${SLUGGER_DID}` })
  })

  it("reports a failed fetch or send as unreachable, with the reason", async () => {
    const down = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard: async () => { throw new Error("connect ECONNREFUSED") }, send: vi.fn() })
    await expect(down(ownerRouteItem("proactive:1", "hello", false, "butler"))).resolves.toEqual({ status: "unreachable", detail: "connect ECONNREFUSED" })
    const refused = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard: async () => card(SLUGGER_DID) as never, send: async () => { throw "not a friend" } })
    await expect(refused(ownerRouteItem("proactive:1", "hello", false, "butler"))).resolves.toEqual({ status: "unreachable", detail: "not a friend" })
  })

  it("probes the pinned card without sending anything", async () => {
    const send = vi.fn()
    const up = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard: async () => card(SLUGGER_DID) as never, send })
    await expect(up.probe!()).resolves.toEqual({ status: "delivered" })
    const other = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard: async () => card("did:key:z6MkOther") as never, send })
    await expect(other.probe!()).resolves.toMatchObject({ status: "unreachable" })
    const down = createA2AOwnerRoute({ cardUrl: CARD_URL, did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity, fetchCard: async () => { throw new Error("connect ETIMEDOUT") }, send })
    await expect(down.probe!()).resolves.toEqual({ status: "unreachable", detail: `A2A to ${CARD_URL}: connect ETIMEDOUT` })
    expect(send).not.toHaveBeenCalled()
  })

  it("uses the real card fetch and sealed send by default", async () => {
    const route = createA2AOwnerRoute({ cardUrl: "http://127.0.0.1:9/.well-known/agent-card.json", did: SLUGGER_DID, words: WORDS, loadIdentity: async () => identity })
    const outcome = await route(ownerRouteItem("proactive:1", "hello", false, "butler"))
    expect(outcome.status).toBe("unreachable")
  })
})

describe("ownerRouteForAgent", () => {
  const bundle = (senses: unknown) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "owner-route-"))
    fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({
      version: 2, enabled: true,
      humanFacing: { provider: "anthropic", model: "claude-opus-4-6" }, agentFacing: { provider: "anthropic", model: "claude-opus-4-6" },
      senses,
    }))
    return root
  }

  it("is the route agent.json names, and none when it names none", async () => {
    expect(ownerRouteForAgent("butler", bundle({ telegram: { enabled: true } }))).toBeUndefined()
    const route = ownerRouteForAgent("butler", bundle({ telegram: { enabled: true, ownerNoticesTo: { cardUrl: "http://127.0.0.1:9/.well-known/agent-card.json", did: SLUGGER_DID } } }))
    expect(route).toBeTypeOf("function")
    // Nothing listens on port 9, so the card fetch fails before the identity is needed.
    await expect(route!(ownerRouteItem("proactive:1", "hello", false, "butler"))).resolves.toMatchObject({ status: "unreachable" })
    expect(loadSelfA2AIdentity).not.toHaveBeenCalled()
  })

  it("signs as this agent's own A2A identity once the pinned card answers", async () => {
    const server = http.createServer((_req, res) => {
      const port = (server.address() as { port: number }).port
      res.setHeader("content-type", "application/json")
      res.end(JSON.stringify({ name: "slugger", url: `http://127.0.0.1:${port}/a2a`, did: SLUGGER_DID }))
    })
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve))
    try {
      const port = (server.address() as { port: number }).port
      const route = ownerRouteForAgent("butler", bundle({ telegram: { enabled: true, ownerNoticesTo: { cardUrl: `http://127.0.0.1:${port}/.well-known/agent-card.json`, did: SLUGGER_DID } } }))
      // The stand-in identity can't seal, so the send fails after the identity is loaded.
      await expect(route!(ownerRouteItem("proactive:1", "hello", false, "butler"))).resolves.toMatchObject({ status: "unreachable" })
      expect(loadSelfA2AIdentity).toHaveBeenCalledWith({ agentName: "butler" })
    } finally {
      await new Promise((resolve) => server.close(resolve))
    }
  })
})

// 2026-12-18: with the route pointing at a card that answered 400, the Butler retried its four held notices on every
// reconcile tick, about once a second each, 1,048 tries in 90 minutes.
describe("retrying held notices while the owner's primary agent is down", () => {
  it("tries a dead peer a bounded number of times in an hour of one-second ticks, at doubling gaps up to 15 minutes", () => {
    let now = 0
    const retry = ownerRouteRetry(() => now)
    const tries: number[] = []
    for (; now < 60 * 60_000; now += 1000) {
      if (!retry.due()) continue
      tries.push(now)
      retry.settle(false)
    }
    const gaps = tries.slice(1).map((at, i) => at - tries[i]!)
    expect(gaps.slice(0, 6)).toEqual([30_000, 60_000, 120_000, 240_000, 480_000, OWNER_ROUTE_RETRY_MAX_MS])
    expect(gaps.every((gap) => gap >= OWNER_ROUTE_RETRY_FIRST_MS && gap <= OWNER_ROUTE_RETRY_MAX_MS)).toBe(true)
    // 0s, 30s, 1.5, 3.5, 7.5, 15.5, 30.5 and 45.5 minutes: eight tries where the tick alone made 3,600.
    expect(tries.length).toBe(8)
  })

  it("starts again from the shortest gap once a pass leaves nothing held", () => {
    let now = 0
    const retry = ownerRouteRetry(() => now)
    for (let i = 0; i < 4; i++) retry.settle(false)
    expect(retry.due()).toBe(false)
    now += OWNER_ROUTE_RETRY_MAX_MS
    retry.settle(true)
    expect(retry.due()).toBe(true)
    retry.settle(false)
    now += OWNER_ROUTE_RETRY_FIRST_MS - 1
    expect(retry.due()).toBe(false)
    now += 1
    expect(retry.due()).toBe(true)
  })

  it("uses the wall clock by default", () => {
    const retry = ownerRouteRetry()
    expect(retry.due()).toBe(true)
    retry.settle(false)
    expect(retry.due()).toBe(false)
  })
})
