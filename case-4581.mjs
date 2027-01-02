// Stuck turns on an installed build: node case-4581.mjs <package folder> <case>. Every model reply is scripted; HOME must be a throwaway folder.
import { createRequire } from "node:module"
import fs from "node:fs"; import os from "node:os"; import path from "node:path"
const [pkg, name] = process.argv.slice(2)
const require = createRequire(path.join(pkg, "package.json"))
const CAP = 60
const M = "]<]minimax[>["
const flag = path.join(os.homedir(), "server-may-start"), calledLog = path.join(os.homedir(), "server-called")
const call = (n, args) => ({ name: n, args: typeof args === "string" ? args : JSON.stringify(args) })
const nothing = (n) => call("find_tools", { query: `zzqx${n}` })
const settle = (answer) => call("settle", { answer, intent: "complete" })
const badText = () => settle(`${M}<invoke name="media_queue${M}</invoke>`)
const badArgs = () => call("settle", '{"answer": "half an ans')
// What the made-up model says to each request: n counts requests, last is true once it is told to report.
let atReport = 0
const MODELS = {
  "rest-for-ever": () => call("rest", { note: "nothing to do" }),
  "report-bad-text": (n, last) => last ? badText() : nothing(n),
  "report-bad-args": (n, last) => last ? badArgs() : nothing(n),
  "report-bad-then-good": (n, last) => !last ? nothing(n) : ++atReport === 1 ? badText() : settle("REAL REPORT: I could not find the queue."),
  "report-good": (n, last) => last ? settle("REAL REPORT: I could not find the queue.") : nothing(n),
  "late-server": (n, last) => {
    if (last) return settle(fs.existsSync(calledLog) ? "REPORT: late tool answered" : "REPORT: late tool never ran")
    if (n < 8) return nothing(n)
    fs.writeFileSync(flag, "yes")
    return fs.existsSync(calledLog) ? settle("REPORT: late tool answered") : call("lateshop_lookup", { item: "film" })
  },
  "server-never-up": (n, last) => last ? settle("REPORT: the tool never came up") : n < 4 ? nothing(n) : call("lateshop_lookup", { item: "film" }),
}
const { setAgentName, getAgentRoot } = require("./dist/heart/identity.js")
const creds = require("./dist/heart/provider-credentials.js")
const sent = [], calls = [], other = [], seenHeld = []
let n = 0, turn = 1, streamed = "", tools = 0
const first = {}
const done = (x) => { fs.writeSync(1, "@@" + JSON.stringify({ case: name, ...first, ...x, modelCalls: n, calls: calls.slice(0, 16), heldShown: seenHeld, serverCalls: fs.existsSync(calledLog) ? fs.readFileSync(calledLog, "utf8").trim().split("\n") : [], sent, streamed: streamed.slice(0, 500), other: [...new Set(other)] }) + "\n"); process.exit(0) }
const sse = (rows) => new Response(new ReadableStream({ start(c) { const e = new TextEncoder(); for (const r of rows) c.enqueue(e.encode(`data: ${JSON.stringify(r)}\n\n`)); c.enqueue(e.encode("data: [DONE]\n\n")); c.close() } }), { headers: { "content-type": "text/event-stream" } })
globalThis.fetch = async (input, init) => {
  const url = String(input?.url ?? input); const raw = init?.body ?? (input?.text ? await input.text() : "")
  if (!/minimax/.test(url)) { other.push(url); throw new Error("no network in this check: " + url) }
  const body = JSON.parse(raw)
  if (!body.stream) return Response.json({ id: "x", object: "chat.completion", created: 1, model: body.model, choices: [{ index: 0, finish_reason: "stop", message: { role: "assistant", content: "ok" } }], usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 } })
  n++
  if (n > CAP) done({ stillGoingAfter: CAP })
  const offered = (body.tools ?? []).map((t) => t.function.name)
  const last = !offered.includes("find_tools")
  if (JSON.stringify(body.messages).includes("HELD-QUESTION-7Q") && seenHeld.at(-1) !== turn) seenHeld.push(turn)
  const c = MODELS[name](n, last)
  calls.push(`${n}${last ? " report" : ""}(${offered.length}): ${c.name} ${c.args.slice(0, 40)}`)
  const row = (delta, finish_reason = null) => ({ id: "x", object: "chat.completion.chunk", created: 1, model: body.model, choices: [{ index: 0, delta, finish_reason }] })
  return sse([row({ role: "assistant", content: "" }), row({ tool_calls: [{ index: 0, id: `call_${n}`, type: "function", function: { name: c.name, arguments: c.args } }] }), { ...row({}, "tool_calls"), usage: { prompt_tokens: 10, completion_tokens: 10, total_tokens: 20 } }])
}
setTimeout(() => done({ timeout: true }), 80000)
try {
  setAgentName("probe"); const root = getAgentRoot("probe")
  if (!root.startsWith(os.homedir())) throw new Error("not the throwaway home: " + root)
  for (const d of ["psyche", "friends"]) fs.mkdirSync(path.join(root, d), { recursive: true })
  for (const f of ["SOUL", "IDENTITY", "LORE", "TACIT", "ASPIRATIONS"]) fs.writeFileSync(path.join(root, "psyche", f + ".md"), `# ${f}\n\nA made-up test agent.\n`)
  const lane = { provider: "minimax", model: "MiniMax-M3" }
  const mcpServers = /server/.test(name) ? { lateshop: { command: process.execPath, args: [path.join(import.meta.dirname, "late-server.mjs"), flag, calledLog] } } : undefined
  fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ version: 2, enabled: true, humanFacing: lane, agentFacing: lane, ...(mcpServers ? { mcpServers } : {}), context: { maxTokens: 80000, contextMargin: 20 }, phrases: { thinking: ["looking"], tool: ["checking"], followup: ["back"] }, senses: { cli: { enabled: false }, a2a: { enabled: false }, telegram: { enabled: true } } }, null, 2))
  const now = new Date().toISOString()
  fs.writeFileSync(path.join(root, "friends", "owner-sam.json"), JSON.stringify({ id: "owner-sam", name: "Sam", trustLevel: "family", admissionState: "active", externalIds: [{ provider: "local", externalId: os.userInfo().username, linkedAt: now }], tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0, createdAt: now, updatedAt: now, schemaVersion: 1 }))
  creds.cacheProviderCredentialRecords("probe", [creds.createProviderCredentialRecord({ provider: "minimax", credentials: { apiKey: "made-up" }, config: {}, provenance: { source: "manual" } })])
  if (name === "rest-for-ever") {
    const { runPrivateRuntimeTurn } = require("./dist/senses/private-runtime.js")
    const { requestPrivateTurnDecision } = require("./dist/heart/private-runtime/policy.js")
    const pending = require("./dist/mind/pending.js"), obligations = require("./dist/arc/obligations.js")
    const origin = { friendId: "owner-sam", channel: "telegram", key: "s1" }, at = Date.now(), id = obligations.generateObligationId(at)
    obligations.createReturnObligation("probe", { id, origin, status: "queued", delegatedContent: "HELD-QUESTION-7Q which film next?", createdAt: at })
    pending.queuePendingMessage(pending.getPrivateRuntimePendingDir("probe"), { from: "probe", ...origin, content: "HELD-QUESTION-7Q which film next?", timestamp: at, delegatedFrom: origin, obligationStatus: "pending", obligationId: id })
    const wake = async (k) => {
      const decision = await requestPrivateTurnDecision({ agent: "probe", origin: "probe", reason: "instinct", providerLane: "inner", triggerSource: "probe", idempotencyKey: `probe-${k}`, budgetClass: "private", originRefs: [{ kind: "probe", id: String(k) }] }, { evaluatePolicy: () => ({ result: "allow", reason: "probe" }) })
      const r = await runPrivateRuntimeTurn({ reason: "instinct", privateTurnDecision: decision })
      return { outcome: r.turnOutcome, modelCalls: n, stillHeld: obligations.listActiveReturnObligations("probe").length }
    }
    first.turn1 = await wake(1)
    turn = 2; n = 0
    first.turn2 = await wake(2)
    done({})
  }
  const { runSenseTurn } = require("./dist/senses/shared-turn.js")
  const r = await runSenseTurn({ agentName: "probe", channel: "telegram", sessionKey: "s1", friendId: "owner-sam", userMessage: "What is in the film queue?",
    deliverySink: { onDelivery: (d) => { sent.push(`${d.kind}: ${d.text}`) } },
    frontendEventSink: { onEvent: (e) => { if (e.type === "tool_started") tools++; if (e.type === "text_delta") streamed += e.data.text ?? e.data.delta ?? ""; if (e.type === "text_cleared") streamed += "<CLEARED>" } } })
  done({ outcome: r.turnOutcome, response: r.response, tools })
} catch (e) { done({ error: String(e?.stack ?? e).slice(0, 500) }) }
