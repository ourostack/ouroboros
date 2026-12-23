import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"
import {
  loadImageProduct, loadProduct, productAcceptanceEventMeta, productAcceptanceMarker, productStandingPolicy, productTelegramAcceptance, productPrivilegedEventSource, productRunAcceptanceApproved, PRODUCT_SEAM_VERSION, productActiveWorkSections, productAgentAmong, productEventSource, productExplainsCareRisk, productFor, productHabit, productIntroduction,
  productOpensTelegramGateway, productSense, productSenseOwnerName, productSenseOwnerReply, productSenseReadiness, productSenseRepairHint, productToolDefinitions, productTelegramGateway, productTelegramOwnerSession, productEvalHouse, hasRelationshipRole, isRelationshipProfile, relationshipProfileId, requiredRelationshipProfileId, productTools, productToolSelection, productTurnContext,
} from "../../../heart/product/active"
import type { ProductToolSelectionInput } from "../../../heart/product/types"
import type { ToolDefinition } from "../../../repertoire/tools-base"
import { product as butlerProduct } from "../../../products/butler"
import { readSanctuaryAcceptanceApproval } from "../../../heart/daemon/sanctuary-acceptance-marker"
import { cacheMachineRuntimeCredentialConfig } from "../../../heart/runtime-credentials"

const PATH = "/opt/example/dist/product.js"
const product = { seamVersion: PRODUCT_SEAM_VERSION, id: "example", agents: ["helper", "old-helper"] }

const relationships = { owner: "boss", household: "guest", event: "alarm", agentPeer: "colleague" }

afterEach(() => { loadProduct(undefined) })

describe("the product seam", () => {
  it("loads nothing when the image names no product, so core behaves as before", () => {
    expect(loadProduct(undefined)).toBeNull()
    expect(productFor("helper")).toBeNull()
  })

  it("answers for each of the product's names, and for no other agent", () => {
    expect(loadProduct(PATH, () => ({ product }))).toBe(product)
    expect(productFor("helper")).toBe(product)
    expect(productFor("old-helper")).toBe(product)
    expect(productFor("slugger")).toBeNull()
  })

  it("loads the module with require by default", () => {
    expect(() => loadProduct("/opt/example/missing-product.js")).toThrow(/product module \/opt\/example\/missing-product.js is invalid: it did not load \(Cannot find module/u)
  })

  it("stops the start when the module is not a valid product", () => {
    const cases: Array<[unknown, RegExp]> = [
      [{}, /does not export `product`/u],
      [null, /does not export `product`/u],
      [{ product: "butler" }, /does not export `product`/u],
      [{ product: { ...product, seamVersion: 2 } }, /seam version 2, and this harness runs version 1/u],
      [{ product: { ...product, id: "Example" } }, /id is not a lowercase name/u],
      [{ product: { ...product, version: "v7.1" } }, /version is not a semantic version/u],
      [{ product: { ...product, version: 7 } }, /version is not a semantic version/u],
      [{ product: { ...product, agents: [] } }, /agents are not a list/u],
      [{ product: { ...product, agents: "helper" } }, /agents are not a list/u],
      [{ product: { ...product, agents: ["helper", 7] } }, /agents are not a list/u],
      [{ product: { ...product, tools: null } }, /tools have no list of definitions/u],
      [{ product: { ...product, tools: {} } }, /tools have no list of definitions/u],
      [{ product: { ...product, tools: { definitions: [null] } } }, /one of its tools has no name/u],
      [{ product: { ...product, tools: { definitions: [{ tool: { function: { name: "" } } }] } } }, /one of its tools has no name/u],
      [{ product: { ...product, tools: { definitions: [{ tool: { function: { name: "probe" } } }] } } }, /its tool probe has no Ouro AX card/u],
      [{ product: { ...product, tools: { definitions: [{ tool: { function: { name: "probe" } }, ax: { id: "tool:other" } }] } } }, /its tool probe has no Ouro AX card/u],
      [{ product: { ...product, tools: { definitions: [0, 1].map(() => ({ tool: { function: { name: "probe" } }, ax: { id: "tool:probe" } })) } } }, /its tools list a name twice/u],
      [{ product: { ...product, agents: ["helper", "helper"] } }, /list a name twice/u],
      [{ product: { ...product, relationships: null } }, /relationships do not name a profile for each of owner, household, event, agentPeer/u],
      [{ product: { ...product, relationships: { ...relationships, event: undefined } } }, /relationships do not name a profile for each/u],
      [{ product: { ...product, relationships: { ...relationships, household: " " } } }, /relationships do not name a profile for each/u],
      [{ product: { ...product, relationships: { ...relationships, household: "boss" } } }, /relationships give one profile two roles/u],
      [{ product: { ...product, a2a: { delegation: { notifyPrincipal: async () => {} } } } }, /takes delegated commands but its relationships do not say who the owner is/u],
      ...["media_search", null, [""], [" "], ["media_search", 7]].map((tools): [unknown, RegExp] =>
        [{ product: { ...product, relationships, a2a: { delegation: { notifyPrincipal: async () => {}, tools } } } }, /lets a delegated command use are not a list of tool names/u]),
      [{ product: { ...product, eventSources: { one: { ready: async () => {}, privileged: [] }, two: { ready: async () => {}, privileged: [] } } } }, /more than one privileged event source/u],
    ]
    for (const [exported, problem] of cases) {
      expect(() => loadProduct(PATH, () => exported)).toThrow(problem)
    }
    expect(() => loadProduct(PATH, () => { throw "boom" })).toThrow(/did not load \(boom\)/u)
    expect(() => loadProduct(PATH, () => ({}))).toThrow(/Rebuild the image/u)
  })

  it("gives a friend's profile the role the product names for it, and nobody a role when there is no product", () => {
    loadProduct(PATH, () => ({ product: { ...product, relationships } }))
    expect(relationshipProfileId("household")).toBe("guest")
    expect(requiredRelationshipProfileId("owner")).toBe("boss")
    expect(hasRelationshipRole("boss", "owner")).toBe(true)
    expect(hasRelationshipRole("guest", "owner")).toBe(false)
    expect(isRelationshipProfile("colleague")).toBe(true)
    expect(isRelationshipProfile("sanctuary-owner")).toBe(false)
    for (const none of [undefined, () => ({ product })]) {
      loadProduct(none ? PATH : undefined, none)
      expect(relationshipProfileId("owner")).toBeUndefined()
      // No profile must not match no role: a friend with no profile is never the owner.
      expect(hasRelationshipRole(undefined, "owner")).toBe(false)
      expect(hasRelationshipRole("boss", "owner")).toBe(false)
      expect(isRelationshipProfile("boss")).toBe(false)
      expect(() => requiredRelationshipProfileId("owner")).toThrow(/no product here says which capability profile is the owner's/u)
    }
  })

  it("says which incidents explain a Care's risk only for the product's own agent", () => {
    const explainsCareRisk = () => true
    loadProduct(PATH, () => ({ product: { ...product, explainsCareRisk } }))
    expect(productExplainsCareRisk(product.agents[0])).toBe(explainsCareRisk)
    expect(productExplainsCareRisk("someone-else")).toBeUndefined()
  })

  it("loads the product the image's runtime policy names, and none when the policy names none or is absent", () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "product-policy-"))
    const policyPath = path.join(dir, "container-runtime.json")
    fs.writeFileSync(policyPath, JSON.stringify({ scheduler: "supercronic", updates: "disabled", product: PATH }))
    const load = vi.fn(() => ({ product }))
    expect(loadImageProduct({ policyPath, load })).toBe(product)
    expect(load).toHaveBeenCalledWith(PATH)
    fs.writeFileSync(policyPath, JSON.stringify({ scheduler: "supercronic", updates: "disabled" }))
    expect(loadImageProduct({ policyPath })).toBeNull()
    expect(loadImageProduct({ policyPath: path.join(dir, "absent.json") })).toBeNull()
    expect(productFor("helper")).toBeNull()
  })

  it("settles the product on the first question in a process that has not loaded one", async () => {
    vi.resetModules()
    let policy: { product?: string } | null = { product: "/opt/example/missing-product.js" }
    vi.doMock("../../../heart/daemon/container-runtime", () => ({ readContainerRuntimePolicy: () => policy }))
    const noImage = Symbol.for("ouro.test.noImageProduct")
    const switches = globalThis as Record<symbol, unknown>
    try {
      // Unit tests' setup says there is no image, so a fresh process answers none without reading the policy.
      expect((await import("../../../heart/product/active")).productFor("butler")).toBeNull()
      vi.resetModules()
      switches[noImage] = false
      const fresh = await import("../../../heart/product/active")
      // A product the image names but that will not load fails every question, never answering as if there were none.
      expect(() => fresh.productFor("butler")).toThrow(/did not load/u)
      expect(() => fresh.productFor("butler")).toThrow(/did not load/u)
      expect(() => fresh.productToolDefinitions()).toThrow(/did not load/u)
      // The reserved event source too: answering none would let any caller record under it.
      expect(() => fresh.productPrivilegedEventSource()).toThrow(/did not load/u)
      policy = null
      expect(fresh.productToolDefinitions()).toEqual([])
      expect(fresh.productFor("butler")).toBeNull()
      expect(fresh.productFor(7)).toBeNull()
    } finally {
      switches[noImage] = true
      vi.doUnmock("../../../heart/daemon/container-runtime")
      vi.resetModules()
    }
  })

  it("finds the one agent the product runs among a daemon's agents", () => {
    loadProduct(PATH, () => ({ product }))
    expect(productAgentAmong(["slugger", "old-helper"])).toBe("old-helper")
    expect(productAgentAmong(["slugger"])).toBeNull()
    expect(productAgentAmong(["helper", "old-helper"])).toBeNull()
  })

  it("registers the Butler under its name and its name from before the rename", () => {
    expect(loadProduct("/opt/ouro/dist/products/butler.js", () => ({ product: butlerProduct }))).toBe(butlerProduct)
    expect(butlerProduct.agents).toEqual(["butler", "sanctuary"])
    expect(productFor("sanctuary")).toBe(butlerProduct)
  })

  it("has the Butler prepare its packaged bundle only when the daemon is told to manage one", () => {
    const input = { mode: "production" as const, managedAgents: ["butler"], bundlesRoot: "/bundles" }
    const plain = butlerProduct.startup!({ ...input, argv: ["node", "daemon-entry.js"] })
    expect(() => plain.preflight()).not.toThrow()
    expect(() => plain.prepareManagedBundle()).not.toThrow()
    // Told to manage a bundle that isn't there: the start stops.
    const missing = butlerProduct.startup!({ ...input, bundlesRoot: path.join(os.tmpdir(), "no-such-bundles"), argv: ["node", "daemon-entry.js", "--package-managed-agent", "butler"] })
    expect(() => missing.preflight()).toThrow(/human-required/u)
    expect(() => missing.prepareManagedBundle()).toThrow(/human-required/u)
  })

  it("answers a habit only for the product's agent and the product's own habit names", () => {
    const sweep = { run: async () => ({ ok: true }), requiresSchedulerAttestation: true }
    loadProduct(PATH, () => ({ product: { ...product, habits: { sweep } } }))
    expect(productHabit("helper", "sweep")).toBe(sweep)
    expect(productHabit("old-helper", "sweep")).toBe(sweep)
    expect(productHabit("slugger", "sweep")).toBeNull()
    expect(productHabit("helper", "other")).toBeNull()
    // Habit names come from bundle files, so a name that is only an object's built-in is no habit.
    expect(productHabit("helper", "constructor")).toBeNull()
    loadProduct(PATH, () => ({ product }))
    expect(productHabit("helper", "sweep")).toBeNull()
  })

  it("has the Butler run its house check in the daemon, fired only with the scheduler's proof", () => {
    expect(Object.keys(butlerProduct.habits!)).toEqual(["sanctuary-health"])
    expect(butlerProduct.habits!["sanctuary-health"]!.requiresSchedulerAttestation).toBe(true)
  })

  it("answers an event source only for the product's agent and the product's own source names", () => {
    const watch = { ready: async () => undefined }
    loadProduct(PATH, () => ({ product: { ...product, eventSources: { watch } } }))
    expect(productEventSource("helper", "watch")).toBe(watch)
    expect(productEventSource("slugger", "watch")).toBeNull()
    expect(productEventSource("helper", "other")).toBeNull()
    expect(productEventSource("helper", "toString")).toBeNull()
    loadProduct(PATH, () => ({ product }))
    expect(productEventSource("helper", "watch")).toBeNull()
  })

  it("names the product's one privileged event source for every caller, and none without one", () => {
    const kinds = [{ eventType: "host.stopped", action: "app.stop", protective: true }]
    loadProduct(PATH, () => ({ product: { ...product, eventSources: { watch: { ready: async () => {} }, guard: { ready: async () => {}, privileged: kinds } } } }))
    expect(productPrivilegedEventSource()).toEqual({ source: "guard", kinds })
    loadProduct(PATH, () => ({ product: { ...product, eventSources: { watch: { ready: async () => {} } } } }))
    expect(productPrivilegedEventSource()).toBeNull()
    loadProduct(PATH, () => ({ product }))
    expect(productPrivilegedEventSource()).toBeNull()
    loadProduct(undefined)
    expect(productPrivilegedEventSource()).toBeNull()
  })

  it("lets the Butler's host watch pause SABnzbd or report on the news server, and nothing else", () => {
    expect(Object.entries(butlerProduct.eventSources!).filter(([, source]) => source.privileged).map(([name]) => name)).toEqual(["sanctuary-usenet"])
    expect(butlerProduct.eventSources!["sanctuary-usenet"]!.privileged!.map(({ eventType, action, protective }) => ({ eventType, action, protective }))).toEqual([
      { eventType: "usenet.protective_action", action: "sabnzbd.pause", protective: true },
      { eventType: "usenet.health_observation", action: "usenet.observe", protective: false },
    ])
  })

  it("gives a turn the product's part of its tool context, and nothing for an agent without one", async () => {
    const turn = { agentName: "helper", channel: "telegram" }
    await expect(productTurnContext(turn)).resolves.toEqual({})
    loadProduct(PATH, () => ({ product }))
    await expect(productTurnContext(turn)).resolves.toEqual({})
    const answerGates = { brevity: true }
    const turnContext = vi.fn(async () => ({ answerGates, agentRoot: "/bundles/helper.ouro" }))
    loadProduct(PATH, () => ({ product: { ...product, turnContext } }))
    await expect(productTurnContext(turn)).resolves.toEqual({ answerGates, agentRoot: "/bundles/helper.ouro" })
    expect(turnContext).toHaveBeenCalledWith(turn)
    await expect(productTurnContext({ agentName: "slugger", channel: "telegram" })).resolves.toEqual({})
  })

  it("fails the turn when the product's turn context fails, unless the turn may run without it", async () => {
    let thrown: unknown = new Error("house config is missing")
    loadProduct(PATH, () => ({ product: { ...product, turnContext: async () => { throw thrown } } }))
    await expect(productTurnContext({ agentName: "helper", channel: "a2a" })).rejects.toThrow("house config is missing")
    await expect(productTurnContext({ agentName: "helper", channel: "inner" }, { tolerant: true })).resolves.toEqual({})
    thrown = "not an error"
    await expect(productTurnContext({ agentName: "helper", channel: "a2a" })).rejects.toBe("not an error")
  })

  it("registers the product's tools for the whole process, and adds them only to its own agent's turns", () => {
    const definition = { tool: { type: "function", function: { name: "helper_tool" } }, ax: { id: "tool:helper_tool" } } as unknown as ToolDefinition
    const select = vi.fn((_input: ProductToolSelectionInput): readonly ToolDefinition[] => [definition])
    const tools = { definitions: [definition], relationshipScoped: true, select }
    const input = { channel: "inner", relationshipScoped: false, providerCapabilities: undefined, context: {}, core: [], mcp: [] }
    expect(productToolDefinitions()).toEqual([])
    expect(productToolSelection("helper", input)).toEqual([])
    loadProduct(PATH, () => ({ product }))
    expect(productTools("helper")).toBeNull()
    expect(productToolDefinitions()).toEqual([])
    expect(productToolSelection("helper", input)).toEqual([])
    loadProduct(PATH, () => ({ product: { ...product, tools: { definitions: [definition] } } }))
    expect(productToolSelection("helper", input)).toEqual([])
    loadProduct(PATH, () => ({ product: { ...product, tools } }))
    expect(productTools("helper")).toBe(tools)
    expect(productTools("slugger")).toBeNull()
    expect(productToolDefinitions()).toEqual([definition])
    expect(productToolSelection("helper", input)).toEqual([definition])
    expect(select).toHaveBeenCalledWith(input)
    expect(productToolSelection("slugger", input)).toEqual([])
    expect(productToolSelection(undefined, input)).toEqual([])
  })

  it("fails the selection when the product's tool selection throws", () => {
    let thrown: unknown = new Error("binding is unreadable")
    const tools = { definitions: [], select: () => { throw thrown } }
    loadProduct(PATH, () => ({ product: { ...product, tools } }))
    const input = { channel: "telegram", relationshipScoped: true, providerCapabilities: undefined, context: {}, core: [], mcp: [] }
    expect(() => productToolSelection("helper", input)).toThrow("binding is unreadable")
    thrown = "not an error"
    expect(() => productToolSelection("helper", input)).toThrow("not an error")
  })

  it("adds the product's status sections for its own agent only, and fails the call when they fail", async () => {
    const input = { agentName: "helper", section: "health", offset: 0, limit: 10 }
    await expect(productActiveWorkSections(input)).resolves.toBeNull()
    loadProduct(PATH, () => ({ product }))
    await expect(productActiveWorkSections(input)).resolves.toBeNull()
    const activeWorkSections = vi.fn(async () => "## helper status")
    loadProduct(PATH, () => ({ product: { ...product, status: { activeWorkSections } } }))
    await expect(productActiveWorkSections(input)).resolves.toBe("## helper status")
    expect(activeWorkSections).toHaveBeenCalledWith(input)
    await expect(productActiveWorkSections({ ...input, agentName: "slugger" })).resolves.toBeNull()
    loadProduct(PATH, () => ({ product: { ...product, status: { activeWorkSections: async () => { throw new Error("ledger unreadable") } } } }))
    await expect(productActiveWorkSections(input)).rejects.toThrow("ledger unreadable")
  })

  it("lets a product judge a core sense's readiness for its own agent only, and fails the status when that judgement fails", () => {
    const input = { runtime: { ok: true, config: {} }, machine: { ok: true, config: {} } }
    expect(productSense("helper", "telegram")).toBeNull()
    expect(productSenseReadiness("helper", "telegram", input)).toBeNull()
    loadProduct(PATH, () => ({ product }))
    expect(productSense("helper", "telegram")).toBeNull()
    expect(productSenseReadiness("helper", "telegram", input)).toBeNull()
    const telegram = { needsMachineConfig: true, readiness: vi.fn(() => ({ configured: true, detail: "gateway" })), repairHint: () => "fix it" }
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram } } }))
    expect(productSense("helper", "telegram")).toBe(telegram)
    expect(productSenseReadiness("helper", "telegram", input)).toEqual({ configured: true, detail: "gateway" })
    expect(telegram.readiness).toHaveBeenCalledWith(input)
    expect(productSenseReadiness("slugger", "telegram", input)).toBeNull()
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram: { ...telegram, readiness: () => { throw new Error("config shape unknown") } } } } }))
    expect(() => productSenseReadiness("helper", "telegram", input)).toThrow("config shape unknown")
  })

  it("gives a product's repair line for its own agent's sense only, and fails the status when that line fails", () => {
    expect(productSenseRepairHint("helper", "telegram")).toBeNull()
    loadProduct(PATH, () => ({ product }))
    expect(productSenseRepairHint("helper", "telegram")).toBeNull()
    const telegram = { needsMachineConfig: false, readiness: () => ({ configured: true, detail: "x" }), repairHint: vi.fn((agent: string) => `fix ${agent}`) }
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram } } }))
    expect(productSenseRepairHint("helper", "telegram")).toBe("fix helper")
    expect(productSenseRepairHint("slugger", "telegram")).toBeNull()
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram: { ...telegram, repairHint: () => { throw new Error("no hint") } } } } }))
    expect(() => productSenseRepairHint("helper", "telegram")).toThrow("no hint")
  })

  it("shows the product's owner name for its own agent only, says Owner otherwise, and fails the turn when the name fails", () => {
    expect(productSenseOwnerName("helper", "telegram")).toBe("Owner")
    const base = { needsMachineConfig: false, readiness: () => ({ configured: true, detail: "x" }), repairHint: () => "fix" }
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram: base } } }))
    expect(productSenseOwnerName("helper", "telegram")).toBe("Owner")
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram: { ...base, ownerName: (agent: string) => `Ada of ${agent}` } } } }))
    expect(productSenseOwnerName("helper", "telegram")).toBe("Ada of helper")
    expect(productSenseOwnerName("slugger", "telegram")).toBe("Owner")
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram: { ...base, ownerName: () => { throw new Error("house unreadable") } } } } }))
    expect(() => productSenseOwnerName("helper", "telegram")).toThrow("house unreadable")
  })

  it("introduces its own agent only, and fails the sense's start when it can't", () => {
    const base = { needsMachineConfig: false, readiness: () => ({ configured: true, detail: "x" }), repairHint: () => "fix" }
    const words = { name: "the Helper", from: "the Helper", owner: "Ada", why: "it is hers" }
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram: base } } }))
    expect(productIntroduction("helper")).toBeNull()
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram: { ...base, introduction: () => words } } } }))
    expect(productIntroduction("helper")).toEqual(words)
    expect(productIntroduction("slugger")).toBeNull()
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram: { ...base, introduction: () => { throw new Error("house unreadable") } } } } }))
    expect(() => productIntroduction("helper")).toThrow("house unreadable")
  })

  it("opens the product's Telegram gateway for its own agent only, and fails the sense's start when it can't", async () => {
    const input = { agentName: "helper", waitForAuthority: true }
    const gateway = { credentials: { botId: "7", authorizedUserId: "1", authorizedChatId: "1" }, authorityTransport: {} as never }
    const openGateway = vi.fn(async () => gateway)
    const load = (telegram: object) => loadProduct("/p.js", () => ({
      product: { seamVersion: 1, id: "p", agents: ["helper"], senses: { telegram: { needsMachineConfig: false, readiness: () => ({ configured: true, detail: "" }), repairHint: () => "", ...telegram } } },
    }))
    expect(await productTelegramGateway(input)).toBeNull()
    load({})
    expect(productOpensTelegramGateway("helper")).toBe(false)
    expect(await productTelegramGateway(input)).toBeNull()

    load({ openGateway })
    expect(productOpensTelegramGateway("helper")).toBe(true)
    expect(await productTelegramGateway(input)).toBe(gateway)
    expect(openGateway).toHaveBeenCalledWith(input)
    expect(productOpensTelegramGateway("slugger")).toBe(false)
    expect(await productTelegramGateway({ ...input, agentName: "slugger" })).toBeNull()
    expect(openGateway).toHaveBeenCalledOnce()

    openGateway.mockRejectedValueOnce(new Error("pins unsafe"))
    await expect(productTelegramGateway(input)).rejects.toThrow("pins unsafe")
  })

  it("runs an eval turn only in the house the agent's own product keeps for it", async () => {
    await expect(productEvalHouse("sanctuary")).rejects.toThrow("no product here has an eval house for sanctuary")
    loadProduct("/p.js", () => ({ product: butlerProduct }))
    expect((await productEvalHouse("sanctuary")).ownerProfileId).toBe("sanctuary-owner")
    await expect(productEvalHouse("slugger")).rejects.toThrow("eval house for slugger")
  })

  it("asks the product how its own agent serves its owner on Telegram, and fails the sense's start when it can't say", async () => {
    const session = { profileId: "owner" } as never
    const ownerSession = vi.fn(async () => session)
    const load = (telegram: object) => loadProduct("/p.js", () => ({
      product: { seamVersion: 1, id: "p", agents: ["helper"], senses: { telegram: { needsMachineConfig: false, readiness: () => ({ configured: true, detail: "" }), repairHint: () => "", ...telegram } } },
    }))
    expect(await productTelegramOwnerSession("helper")).toBeNull()
    load({})
    expect(await productTelegramOwnerSession("helper")).toBeNull()

    load({ ownerSession })
    expect(await productTelegramOwnerSession("helper")).toBe(session)
    expect(ownerSession).toHaveBeenCalledWith("helper")
    expect(await productTelegramOwnerSession("slugger")).toBeNull()
    expect(ownerSession).toHaveBeenCalledOnce()

    ownerSession.mockRejectedValueOnce(new Error("house unreadable"))
    await expect(productTelegramOwnerSession("helper")).rejects.toThrow("house unreadable")
  })

  it("lets the product present its own agent's replies to the owner, sends others unchanged, and fails the send when it fails", () => {
    const reply = { request: "why?", text: "because" }
    expect(productSenseOwnerReply("helper", "telegram", reply)).toBe("because")
    const base = { needsMachineConfig: false, readiness: () => ({ configured: true, detail: "x" }), repairHint: () => "fix" }
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram: base } } }))
    expect(productSenseOwnerReply("helper", "telegram", reply)).toBe("because")
    const presentOwnerReply = vi.fn((_agent: string, { request, text }: { request: string | null; text: string }) => `${text}, since ${request}`)
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram: { ...base, presentOwnerReply } } } }))
    expect(productSenseOwnerReply("helper", "telegram", reply)).toBe("because, since why?")
    expect(presentOwnerReply).toHaveBeenCalledWith("helper", reply)
    expect(productSenseOwnerReply("slugger", "telegram", reply)).toBe("because")
    loadProduct(PATH, () => ({ product: { ...product, senses: { telegram: { ...base, presentOwnerReply: () => { throw new Error("bad reply") } } } } }))
    expect(() => productSenseOwnerReply("helper", "telegram", reply)).toThrow("bad reply")
  })

  it("has the Butler rewrite only the exact download question's credit reply, for the owner of its own agent", () => {
    const present = butlerProduct.senses!.telegram!.presentOwnerReply!
    const broken = "SABnzbd says credit is exhausted. Top up at https://www.astraweb.com/login."
    expect(present("butler", { request: "why aren't my shows downloading?", text: broken })).toMatch(/^Downloads are paused to protect your prepaid credit\./u)
    expect(present("butler", { request: "why is it slow?", text: broken })).toBe(broken)
    expect(present("butler", { request: null, text: broken })).toBe(broken)
  })

  it("reads the product's acceptance run for its own agent only, gives its digest as event meta, and fails the caller when the read fails", () => {
    expect(productAcceptanceMarker("helper")).toBeNull()
    expect(productAcceptanceEventMeta("helper")).toEqual({})
    loadProduct(PATH, () => ({ product }))
    expect(productAcceptanceMarker("helper")).toBeNull()
    const run = { scenarioHandleDigest: "a".repeat(64), label: "unit-16d-whats-up" }
    const marker = vi.fn((_agent: string) => run as typeof run | null)
    const acceptance = { marker, runApproved: <T>(_approval: unknown, operation: () => T) => operation() }
    loadProduct(PATH, () => ({ product: { ...product, acceptance } }))
    expect(productAcceptanceMarker("helper")).toBe(run)
    expect(marker).toHaveBeenCalledWith("helper")
    expect(productAcceptanceEventMeta("old-helper")).toEqual({ scenarioHandleDigest: "a".repeat(64) })
    expect(productAcceptanceMarker("slugger")).toBeNull()
    marker.mockReturnValueOnce(null)
    expect(productAcceptanceEventMeta("helper")).toEqual({})
    loadProduct(PATH, () => ({ product: { ...product, acceptance: { ...acceptance, marker: () => { throw new Error("marker is invalid") } } } }))
    expect(() => productAcceptanceMarker("helper")).toThrow("marker is invalid")
  })

  it("gives the product's Telegram evidence rules to its own agent only, and none when it has no rules", () => {
    expect(productTelegramAcceptance("helper")).toBeNull()
    const acceptance = { marker: () => null, runApproved: <T>(_approval: unknown, operation: () => T) => operation() }
    loadProduct(PATH, () => ({ product: { ...product, acceptance } }))
    expect(productTelegramAcceptance("helper")).toBeNull()
    const telegram = { evidenceVersion: () => "v3" as const, answeringTool: () => null, recordTurn: async () => undefined }
    loadProduct(PATH, () => ({ product: { ...product, acceptance: { ...acceptance, telegram } } }))
    expect(productTelegramAcceptance("helper")).toBe(telegram)
    expect(productTelegramAcceptance("slugger")).toBeNull()
  })

  it("gives the owner's standing policy to the product's own agent only, and lets a policy that can't be read fail the caller", () => {
    expect(productStandingPolicy("helper", "/agent")).toBeNull()
    loadProduct(PATH, () => ({ product }))
    expect(productStandingPolicy("helper", "/agent")).toBeNull()
    const standingPolicy = vi.fn((_agentRoot: string) => ({ version: 3, keys: ["service:books"] }))
    loadProduct(PATH, () => ({ product: { ...product, standingPolicy } }))
    expect(productStandingPolicy("helper", "/agent")).toEqual({ version: 3, keys: ["service:books"] })
    expect(standingPolicy).toHaveBeenCalledWith("/agent")
    expect(productStandingPolicy("slugger", "/agent")).toBeNull()
    standingPolicy.mockImplementationOnce(() => { throw new Error("policy is corrupt") })
    expect(() => productStandingPolicy("helper", "/agent")).toThrow("policy is corrupt")
  })

  it("runs an approved call inside the product's acceptance run for its own agent, and plainly otherwise", () => {
    const approval = { approvalId: "approval-1", argumentDigest: "b".repeat(64) }
    expect(productRunAcceptanceApproved("helper", approval, () => "plain")).toBe("plain")
    const runApproved = vi.fn(<T>(_approval: unknown, operation: () => T): T => operation())
    loadProduct(PATH, () => ({ product: { ...product, acceptance: { marker: () => null, runApproved } } }))
    expect(productRunAcceptanceApproved("helper", approval, () => "bound")).toBe("bound")
    expect(runApproved).toHaveBeenCalledWith(approval, expect.any(Function))
    expect(productRunAcceptanceApproved("slugger", approval, () => "plain")).toBe("plain")
    expect(runApproved).toHaveBeenCalledTimes(1)
  })

  it("has the Butler bind an approved call to its acceptance run, refusing an approval that isn't one", () => {
    const approval = { approvalId: "approval-1", argumentDigest: "c".repeat(64) }
    expect(butlerProduct.acceptance!.runApproved(approval, () => readSanctuaryAcceptanceApproval())).toEqual(approval)
    expect(() => butlerProduct.acceptance!.runApproved({ approvalId: "", argumentDigest: "x" }, () => "ran")).toThrow("acceptance approval context is invalid")
    expect(butlerProduct.acceptance!.marker("slugger")).toBeNull()
  })

  it("judges the Butler's Telegram ready only with both configs readable and no bot token in either, since the gateway holds it", () => {
    const telegram = butlerProduct.senses!.telegram!
    const both = (runtime: Record<string, unknown>, machine: Record<string, unknown>, ok = { runtime: true, machine: true }) => telegram.readiness({ runtime: { ok: ok.runtime, config: runtime }, machine: { ok: ok.machine, config: machine } })
    expect(telegram.needsMachineConfig).toBe(true)
    expect(both({}, {})).toEqual({ configured: true, detail: "root authority transport; gateway validated at process startup" })
    expect(both({ telegramBotToken: "123:leaked" }, {}).configured).toBe(false)
    expect(both({}, { telegramBotToken: "123:leaked" }).configured).toBe(false)
    expect(both({}, {}, { runtime: true, machine: false })).toEqual({ configured: false, detail: "root authority migration requires available tokenless credential inventories" })
    expect(both({}, {}, { runtime: false, machine: true }).configured).toBe(false)
    expect(telegram.repairHint("butler")).toBe("Agent-runnable: complete or recover the root authority migration; do not restore a resident Telegram token.")
  })

  it("gives the Butler's turns its house runtime, which needs the machine's house config", async () => {
    loadProduct("/opt/ouro/dist/products/butler.js", () => ({ product: butlerProduct }))
    await expect(productTurnContext({ agentName: "butler", channel: "telegram" })).rejects.toThrow(/machine runtime config is missing/u)
  })

  it("holds the Butler's house and Usenet events until its machine config has what each needs", async () => {
    cacheMachineRuntimeCredentialConfig("sanctuary", {})
    await expect(butlerProduct.eventSources!["sanctuary-health"]!.ready("sanctuary")).rejects.toThrow(/\[agent-runnable\] Sanctuary machine runtime/u)
    await expect(butlerProduct.eventSources!["sanctuary-usenet"]!.ready("sanctuary")).rejects.toThrow(/\[agent-runnable\] Sanctuary machine runtime/u)
  })
})
