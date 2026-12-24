import { afterEach, describe, expect, it } from "vitest"
import * as path from "node:path"
import { FileFriendStore, upsertAgentPeer } from "@ouro.bot/friends"
import { createTmpBundle, type TmpBundleHandle } from "../test-helpers/tmpdir-bundle"
import { failureReportsToolDefinition, reportFailureToolDefinition } from "../../repertoire/tools-escalation"
import { setEscalationGrant } from "../../a2a/escalation-grants"
import { FileOutboxStore } from "../../a2a/outbox-store"

let tmp: TmpBundleHandle | null = null
afterEach(() => { tmp?.cleanup(); tmp = null })

const run = (args: Record<string, unknown>, agentRoot?: string, session?: { friendId: string; channel: string; key: string }) =>
  reportFailureToolDefinition.handler(args as never, { ...(agentRoot ? { agentRoot } : {}), ...(session ? { currentSession: { ...session, sessionPath: "/x" } } : {}) } as never) as Promise<string>

async function withPeer() {
  tmp = createTmpBundle({ agentName: `report-tool-${Date.now()}` })
  const store = new FileFriendStore(path.join(tmp.agentRoot, "friends"))
  const peer = await upsertAgentPeer(store, { name: "Claude Code", agentId: "did:key:zC", trustLevel: "family", a2a: { did: "did:key:zC", agentId: "did:key:zC", endpointUrl: "https://c.example/a2a" } })
  await store.put(peer.id, { ...peer, admissionState: "active" })
  return { agentRoot: tmp.agentRoot, peerId: peer.id }
}

describe("report_failure tool", () => {
  it("has a card, and its refusal without a runtime ends with the code the card names", async () => {
    expect(reportFailureToolDefinition.ax).toMatchObject({ id: "tool:report_failure", group: "turn-escalation", effect: "write" })
    expect(await run({ owner_words: "a", tried: "b", error: "c" })).toBe("report_failure is unavailable: no agent runtime. (code: no-agent-runtime)")
  })

  it("is shaped for the model: three required fields and a severity enum", () => {
    const fn = reportFailureToolDefinition.tool.function
    expect(fn.name).toBe("report_failure")
    expect(fn.parameters).toMatchObject({ required: ["owner_words", "tried", "error"], additionalProperties: false })
    expect((fn.parameters as { properties: { severity: { enum: string[] } } }).properties.severity.enum).toEqual(["low", "medium", "high"])
  })

  it("tells the model to file at once when asked for something it cannot do, never to ask permission first", () => {
    const description = reportFailureToolDefinition.tool.function.description
    expect(description).toMatch(/files at once and needs nothing from the person who asked/i)
    expect(description).not.toMatch(/permission/i)
  })

  it("needs an agent runtime", async () => {
    expect(await run({})).toContain("unavailable")
  })

  it("files into the escalation holder's outbox, taking the session from the runtime and defaulting severity", async () => {
    const { agentRoot, peerId } = await withPeer()
    setEscalationGrant(agentRoot, peerId, { grant: true, source: "test", did: "did:key:z6MkHolderOne" })
    const out = JSON.parse(await run({ owner_words: "dim the lights", tried: "searched tools", error: "no lights tool", failed_tool: "lights", severity: "bogus" }, agentRoot, { friendId: "ari", channel: "telegram", key: "chat-1" }))
    expect(out).toMatchObject({ filed: true, duplicate: false, recipients: 1 })
    expect(out.tellThem).toBe(`i couldn't do this one, so it's filed with the engineers who fix me (report ${out.shortId}).`)
    const entries = new FileOutboxStore(agentRoot).list(peerId).entries
    expect(entries).toHaveLength(1)
    expect(entries[0]!.body).toContain("telegram/chat-1")
    expect(entries[0]!.body).toContain("(medium)")
    const again = JSON.parse(await run({ owner_words: "dim the lights", tried: "searched tools", error: "no lights tool", failed_tool: "lights", severity: "high" }, agentRoot))
    expect(again.duplicate).toBe(true)
  })

  it("explains why nothing was filed, and treats non-string fields as missing", async () => {
    const { agentRoot } = await withPeer()
    expect(await run({ owner_words: "x", tried: "y", error: "z" }, agentRoot)).toContain("no_escalation_peer")
    expect(await run({ owner_words: 1, tried: null }, agentRoot)).toContain("invalid")
    expect(await run({ owner_words: 1, tried: null }, agentRoot)).toMatch(/^Not filed \(invalid\): .* \(code: report-not-filed\)$/s)
  })

  it("distinguishes a saved local report from a delivered escalation", async () => {
    const { agentRoot } = await withPeer()
    const result = JSON.parse(await run({ owner_words: "track the task", tried: "read history", error: "incomplete history" }, agentRoot))
    expect(result).toMatchObject({ filed: false, saved: true, delivery: "pending_authorization", recipients: 0 })
    expect(result.tellThem).toBe(`i couldn't do this one. i saved a report about it (${result.shortId}), but it hasn't reached the engineers yet.`)
    expect(result.localPath).toContain(path.join(agentRoot, "state", "reports"))
    expect(result.recovery).toContain("human-required")
  })
})

describe("failure_reports tool", () => {
  const reports = (args: Record<string, unknown>, agentRoot?: string) =>
    failureReportsToolDefinition.handler(args as never, (agentRoot ? { agentRoot } : {}) as never) as Promise<string>

  it("has a card, and needs an agent runtime", async () => {
    expect(failureReportsToolDefinition.ax).toMatchObject({ id: "tool:failure_reports", group: "turn-escalation", effect: "write" })
    expect(await reports({})).toBe("failure_reports is unavailable: no agent runtime. (code: no-agent-runtime)")
  })

  it("lists, reads and closes the agent's own report, naming recipients and when each copy went out", async () => {
    const { agentRoot, peerId } = await withPeer()
    setEscalationGrant(agentRoot, peerId, { grant: true, source: "test", did: "did:key:z6MkHolderOne" })
    const filed = JSON.parse(await run({ owner_words: "remove the fake copy", tried: "media_blocklist", error: "fake file" }, agentRoot, { friendId: "ari", channel: "telegram", key: "c" }))
    expect(filed.next).toContain("failure_reports")
    await run({ owner_words: "dim the lights", tried: "searched tools", error: "no lights tool" }, agentRoot)
    const listed = JSON.parse(await reports({}, agentRoot)).reports
    expect(listed).toHaveLength(2)
    expect(listed.every((r: { status: string }) => r.status === "open")).toBe(true)

    const read = JSON.parse(await reports({ id: filed.shortId }, agentRoot))
    expect(read).toMatchObject({ shortId: filed.shortId, status: "open", asked: "remove the fake copy", recipients: ["Claude Code"], dispatches: [{ to: "Claude Code", copy: "waiting" }] })
    expect(read.closedAt).toBeUndefined()

    const closed = JSON.parse(await reports({ id: filed.shortId, close_reason: "reject_file at 12:45Z: file gone, still monitored" }, agentRoot))
    expect(closed).toMatchObject({ closed: true, report: { status: "closed", closedReason: "reject_file at 12:45Z: file gone, still monitored", dispatches: [{ to: "Claude Code", copy: "withdrawn" }] } })
    expect(new FileOutboxStore(agentRoot).list(peerId).entries).toHaveLength(1)
    expect(JSON.parse(await reports({}, agentRoot)).reports.map((r: { status: string }) => r.status)).toEqual(["open", "closed"])
    expect(await reports({ id: filed.shortId, close_reason: "again" }, agentRoot)).toContain("(code: not-open)")
  })

  it("names an unknown id and how to find the right one", async () => {
    const { agentRoot } = await withPeer()
    expect(await reports({ id: "nope" }, agentRoot)).toContain("(code: unknown-report)")
    expect(await reports({ id: "nope", close_reason: "x" }, agentRoot)).toContain("(code: unknown-report)")
  })

  it("shows a fix that went live as the close reason, and a recipient no longer in the store by id", async () => {
    const { agentRoot } = await withPeer()
    const { fileFailureReport, listFailureReports } = await import("../../heart/failure-reports")
    const fs = await import("node:fs")
    await fileFailureReport(agentRoot, new FileFriendStore(path.join(agentRoot, "friends")), { ownerWords: "a", tried: "b", error: "c", severity: "low", origin: { friendId: null, channel: null, key: null } })
    const [record] = listFailureReports(agentRoot)
    fs.writeFileSync(path.join(agentRoot, "state", "reports", `${record!.id}.json`), JSON.stringify({ ...record, recipients: ["gone"], status: "closed", closedAt: "2026-12-19T00:00:00.000Z", resolution: { version: "1.0.0", note: "Fixed." } }))
    expect(JSON.parse(await reports({ id: record!.id }, agentRoot))).toMatchObject({ recipients: ["gone"], fix: { version: "1.0.0", note: "Fixed." }, closedReason: "its fix went live" })
  })
})
