import { createRequire } from "node:module"
import fs from "node:fs"; import os from "node:os"; import path from "node:path"
const [pkg, setup, after, textName] = process.argv.slice(2)
const require = createRequire(path.join(pkg, "package.json"))
const M = "]<]minimax[>["
const EXACT = `${M}<invoke name="media_queue${M}</invoke>`
const FULL = `${M}<tool_call>${M}<invoke name="send_message">${M}<parameter name="to">sam</parameter>${M}<parameter name="content">secret words</parameter>${M}</invoke>${M}</tool_call>`
const TEXTS = {
  exact: { parts: [EXACT], bad: true },
  "one-char-chunks": { parts: [...EXACT], bad: true },
  "split-in-marker": { parts: ["]<]mini", "max[>[<inv", 'oke name="media_queue]<]minimax', "[>[</invoke>"], bad: true },
  "words-before": { parts: ["Let me check that for you.\n\n", EXACT], bad: true },
  "words-after": { parts: [EXACT, "\n\nChecking now."], bad: true },
  "code-fence": { parts: ["```\n" + EXACT + "\n```"], bad: true },
  "after-think": { parts: ["<think>I need the queue.</think>\n" + EXACT], bad: true },
  "complete-call": { parts: [FULL], bad: true },
  "documented-form": { parts: ['<minimax:tool_call>\n<invoke name="media_queue">\n<parameter name="limit">5</parameter>\n</invoke>\n</minimax:tool_call>'], bad: true },
  "bare-invoke": { parts: ['<invoke name="media_queue">\n<parameter name="limit">5</parameter>\n</invoke>'], bad: true },
  "cut-off": { parts: [`${M}<invoke name="media_queue`], bad: true },
  "inside-settle": { call: { name: "settle", args: { answer: EXACT, intent: "complete" } }, bad: true },
  "inside-speak": { call: { name: "speak", args: { message: EXACT } }, bad: true },
  "beside-settle": { parts: [EXACT], call: { name: "settle", args: { answer: "The queue has four films.", intent: "complete" } }, bad: true },
  "plain-settle": { call: { name: "settle", args: { answer: "The queue has four films.", intent: "complete" } } },
  "plain-rest": { call: { name: "rest", args: { note: "done" } } },
  "ok-prose": { parts: ["The queue has four films."] },
  "ok-tool-name": { parts: ["The tool is called media_queue, and it lists what is waiting."] },
  "ok-xml-talk": { parts: ["In XML you close a tag you opened: <b>hi</b>. MiniMax is a company."] },
}
const text = TEXTS[textName]
const { setAgentName, getAgentRoot } = require("./dist/heart/identity.js")
const creds = require("./dist/heart/provider-credentials.js")
const requests = [], other = []
let n = 0
const sse = (rows, enc = new TextEncoder()) => new Response(new ReadableStream({ async start(c) {
  for (const r of rows) { c.enqueue(enc.encode(`data: ${JSON.stringify(r)}\n\n`)); await new Promise((f) => setTimeout(f, 1)) }
  c.enqueue(enc.encode("data: [DONE]\n\n")); c.close() } }), { headers: { "content-type": "text/event-stream" } })
globalThis.fetch = async (input, init) => {
  const url = String(input?.url ?? input); const raw = init?.body ?? (input?.text ? await input.text() : "")
  if (/anthropic/.test(url) && !/minimax/.test(url)) {
    requests.push("anthropic:400")
    return new Response(JSON.stringify({ type: "error", error: { type: "invalid_request_error", message: "Your credit balance is too low on every gateway key" } }), { status: 400, headers: { "content-type": "application/json" } })
  }
  if (!/minimax/.test(url)) { other.push(url); throw new Error("no network in this check: " + url) }
  const body = JSON.parse(raw)
  const tools = (body.tools ?? []).map((t) => t.function?.name ?? t.name)
  if (!body.stream) { requests.push(`minimax:plain`); return Response.json({ id: "x", object: "chat.completion", created: 1, model: body.model, choices: [{ index: 0, finish_reason: "stop", message: { role: "assistant", content: "ok" } }], usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 } }) }
  n++
  requests.push(`minimax:tools=${tools.length},choice=${JSON.stringify(body.tool_choice)}`)
  let step = text
  if (n > 1 && after === "corrected") step = tools.includes("settle") ? { call: { name: "settle", args: { answer: "CORRECTED", intent: "complete" } } } : { parts: ["CORRECTED"] }
  const row = (delta, finish_reason = null) => ({ id: "x", object: "chat.completion.chunk", created: 1, model: body.model, choices: [{ index: 0, delta, finish_reason }] })
  const rows = [row({ role: "assistant", content: "" }), ...(step.parts ?? []).map((p) => row({ content: p }))]
  if (step.call) rows.push(row({ tool_calls: [{ index: 0, id: `call_${n}`, type: "function", function: { name: step.call.name, arguments: JSON.stringify(step.call.args) } }] }))
  rows.push({ ...row({}, step.call ? "tool_calls" : "stop"), usage: { prompt_tokens: 10, completion_tokens: 10, total_tokens: 20 } })
  return sse(rows)
}
const out = { setup, after, text: textName, bad: !!text.bad }
const done = (x) => { fs.writeSync(1, "@@" + JSON.stringify({ ...out, ...x, modelCalls: n, requests: [...new Set(requests)], other: [...new Set(other)] }) + "\n"); process.exit(0) }
setTimeout(() => done({ timeout: true, sent, tools, streamed }), 40000)
const sent = [], tools = []; let streamed = ""
try {
  setAgentName("probe"); const root = getAgentRoot("probe")
  if (!root.startsWith(os.homedir())) throw new Error("not the throwaway home: " + root)
  fs.mkdirSync(path.join(root, "psyche"), { recursive: true }); fs.mkdirSync(path.join(root, "friends"), { recursive: true })
  for (const f of ["SOUL", "IDENTITY", "LORE", "TACIT", "ASPIRATIONS"]) fs.writeFileSync(path.join(root, "psyche", f + ".md"), `# ${f}\n\nA made-up test agent.\n`)
  const mm = { provider: "minimax", model: "MiniMax-M3" }, cl = { provider: "anthropic", model: "claude-opus-5-5" }
  const fallback = setup.includes("fallback")
  const lane = fallback ? cl : mm
  fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ version: 2, enabled: true, humanFacing: lane, agentFacing: lane, ...(fallback ? { providerFallback: [mm] } : {}), context: { maxTokens: 80000, contextMargin: 20 }, phrases: { thinking: ["looking"], tool: ["checking"], followup: ["back"] }, senses: { cli: { enabled: false }, a2a: { enabled: false }, telegram: { enabled: true } } }, null, 2))
  const now = new Date().toISOString(), user = os.userInfo().username
  fs.writeFileSync(path.join(root, "friends", "owner-sam.json"), JSON.stringify({ id: "owner-sam", name: "Sam", trustLevel: "family", admissionState: "active", externalIds: [{ provider: "local", externalId: user, linkedAt: now }], tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0, createdAt: now, updatedAt: now, schemaVersion: 1 }))
  creds.cacheProviderCredentialRecords("probe", [
    creds.createProviderCredentialRecord({ provider: "minimax", credentials: { apiKey: "made-up" }, config: {}, provenance: { source: "manual" } }),
    creds.createProviderCredentialRecord({ provider: "anthropic", credentials: { setupToken: "sk-ant-oat01-" + "a".repeat(90) }, config: {}, provenance: { source: "manual" } })])
  if (setup.startsWith("tui")) {
    // The terminal app's own screen store, fed by one turn.
    const { TuiStore, createTuiCallbacks } = require("./dist/senses/cli/tui-store.js")
    const { runAgent } = require("./dist/heart/core.js")
    const store = new TuiStore(), cb = createTuiCallbacks(store)
    let refusals = 0
    const options = setup.includes("notools") ? { tools: [], hardDisableTools: true, toolContext: { signin: async () => undefined } }
      : { toolContext: { signin: async () => undefined }, requiredToolCalls: { names: [], retryMessage: "unused", validateTerminalAnswer: (a) => { if (a === "CORRECTED") return undefined; refusals++; return "Use current evidence." } } }
    const r = await runAgent([{ role: "system", content: "A made-up test agent." }, { role: "user", content: "What is in the film queue?" }], cb, "cli", undefined, options)
    const liveBeforeFlush = store.live.streamingText
    cb.flushMarkdown()
    done({ outcome: r.outcome, refusals, live: liveBeforeFlush, error: store.live.errorMessage, history: store.completedMessages.filter((m) => m.role === "assistant").map((m) => m.content) })
  }
  const { runSenseTurn } = require("./dist/senses/shared-turn.js")
  const r = await runSenseTurn({ agentName: "probe", channel: setup.split("-")[0], sessionKey: "s1", friendId: "owner-sam", userMessage: "What is in the film queue?", ...(setup.includes("notools") ? { disableTools: true } : {}),
    deliverySink: { onDelivery: (d) => { sent.push(`${d.kind}: ${d.text}`) } },
    frontendEventSink: { onEvent: (e) => { if (e.type === "tool_started") tools.push(e.data.name ?? JSON.stringify(e.data)); if (e.type === "text_delta") streamed += e.data.text ?? e.data.delta ?? JSON.stringify(e.data); if (e.type === "text_cleared") streamed += "<CLEARED>" } } })
  done({ outcome: r.turnOutcome, response: r.response, sent, tools, streamed })
} catch (e) { done({ error: String(e?.message ?? e).slice(0, 400), sent, tools, streamed }) }
