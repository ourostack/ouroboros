import * as fs from "node:fs"
import * as path from "node:path"
import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest"
import { delegationOptionsFor, escalationOptionsFor, RUNNING_HARNESS_VERSION, sendOwnerNoticeViaTelegram } from "../../a2a/escalation-wiring"
import { getAgentRoot } from "../../heart/identity"
import { loadProduct } from "../../heart/product/active"
import { registerGlobalLogSink, type LogEvent } from "../../nerves"

const PATH = "/opt/example/dist/product.js"
const fixture = { seamVersion: 1 as const, id: "example", agents: ["helper"] as [string], relationships: { owner: "boss", household: "guest", event: "alarm", agentPeer: "colleague" } }

const repoRoot = path.resolve(__dirname, "../../..")

describe("escalation wiring", () => {
  it("reports the harness's own package version", () => {
    const pkg = JSON.parse(fs.readFileSync(path.join(repoRoot, "package.json"), "utf8")) as { version: string }
    expect(RUNNING_HARNESS_VERSION).toBe(pkg.version)
  })

  afterEach(() => { loadProduct(undefined) })

  it("passes escalation only for an agent whose product files and confirms failure reports", async () => {
    const send = vi.fn().mockResolvedValue(undefined)
    expect(escalationOptionsFor("helper", send)).toEqual({})
    loadProduct(PATH, () => ({ product: fixture }))
    expect(escalationOptionsFor("helper", send)).toEqual({})
    loadProduct(PATH, () => ({ product: { ...fixture, a2a: { escalation: true } } }))
    const options = escalationOptionsFor("helper", send)
    expect(options.escalation?.runningVersion).toBe(RUNNING_HARNESS_VERSION)
    await options.escalation!.notifyOwner({ noticeId: "n", text: "t" })
    expect(send).toHaveBeenCalledWith({ noticeId: "n", text: "t" })
    expect(escalationOptionsFor("slugger", send)).toEqual({})
  })

  it("compares a fix with the product's own version when the product has one, since its releases carry the fix", () => {
    loadProduct(PATH, () => ({ product: { ...fixture, version: "7.1.0-alpha.3", a2a: { escalation: true } } }))
    expect(escalationOptionsFor("helper", vi.fn()).escalation?.runningVersion).toBe("7.1.0-alpha.3")
  })

  it("passes delegation only for an agent whose product accepts delegated commands, announcing each through the product", async () => {
    expect(delegationOptionsFor("helper")).toEqual({})
    loadProduct(PATH, () => ({ product: { ...fixture, a2a: { escalation: true } } }))
    expect(delegationOptionsFor("helper")).toEqual({})
    const notifyPrincipal = vi.fn().mockResolvedValue(undefined)
    loadProduct(PATH, () => ({ product: { ...fixture, a2a: { delegation: { notifyPrincipal } } } }))
    const { delegation } = delegationOptionsFor("helper")
    expect(delegation).toMatchObject({ principalProfileId: "boss", agentRoot: getAgentRoot("helper"), productTools: [] })
    loadProduct(PATH, () => ({ product: { ...fixture, a2a: { delegation: { notifyPrincipal, tools: ["probe"] } } } }))
    expect(delegationOptionsFor("helper").delegation?.productTools).toEqual(["probe"])
    await delegation!.notifyPrincipal({ noticeId: "n", text: "t" })
    expect(notifyPrincipal).toHaveBeenCalledWith("helper", { noticeId: "n", text: "t" })
    expect(delegationOptionsFor("slugger")).toEqual({})
    notifyPrincipal.mockRejectedValueOnce(new Error("telegram down"))
    const events: LogEvent[] = []
    onTestFinished(registerGlobalLogSink((entry) => { events.push(entry) }))
    await expect(delegation!.notifyPrincipal({ noticeId: "n", text: "t" })).rejects.toThrow("telegram down")
    expect(events).toContainEqual(expect.objectContaining({ event: "daemon.product_hook_error", meta: expect.objectContaining({ productId: "example", hook: "a2a.delegation.notifyPrincipal", agent: "helper", reason: "telegram down" }) }))
  })

  it("sends the notice through the Telegram owner path with a timeout", async () => {
    const sendTelegramOwnerNotice = vi.fn().mockResolvedValue(undefined)
    vi.resetModules()
    vi.doMock("../../senses/telegram", () => ({ sendTelegramOwnerNotice }))
    const { sendOwnerNoticeViaTelegram: send } = await import("../../a2a/escalation-wiring")
    await send("sanctuary", { noticeId: "n", text: "t" })
    expect(sendTelegramOwnerNotice).toHaveBeenCalledWith("sanctuary", expect.objectContaining({ noticeId: "n", text: "t", signal: expect.any(AbortSignal) }))
    vi.doUnmock("../../senses/telegram")
    expect(typeof sendOwnerNoticeViaTelegram).toBe("function")
  })

  it("the A2A sense passes the product's delegation to the server", () => {
    const source = fs.readFileSync(path.join(repoRoot, "src/senses/a2a-entry.ts"), "utf8")
    const call = source.slice(source.indexOf("await startA2AServer({"))
    expect(call.slice(0, 1200)).toContain("...delegationOptionsFor(agentName)")
  })

  it.each(["src/senses/a2a-entry.ts", "src/heart/daemon/cli-exec.ts"])("%s passes escalation to the server", (file) => {
    const source = fs.readFileSync(path.join(repoRoot, file), "utf8")
    const call = source.slice(source.indexOf("await startA2AServer({"))
    expect(call.slice(0, 1200)).toContain("...escalationOptionsFor(")
  })
})
