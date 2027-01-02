// A made-up Anthropic endpoint. /cc plays Claude Code's model, /agent the v1 agent's. No model, no account.
import http from "node:http"; import fs from "node:fs"
const log = (o) => fs.appendFileSync(process.env.MOCK_LOG, JSON.stringify(o) + "\n")
const NONCE = process.env.NONCE, text = (c) => typeof c === "string" ? c : (c ?? []).map((b) => b.type === "text" ? b.text : b.type === "tool_result" ? text(b.content) : "").join("\n")
http.createServer((q, s) => { let d = ""; q.on("data", (c) => d += c).on("end", () => {
  let b = {}; try { b = JSON.parse(d) } catch {}
  const who = q.url.startsWith("/cc") ? "cc" : "agent"
  const json = (o, c = 200) => { s.writeHead(c, { "content-type": "application/json" }); s.end(JSON.stringify(o)) }
  if (q.method !== "POST" || !q.url.includes("/messages")) { log({ who, method: q.method, url: q.url }); return json({}) }
  if (q.url.includes("count_tokens")) return json({ input_tokens: 10 })
  const tools = (b.tools ?? []).map((t) => t.name), msgs = b.messages ?? []
  const all = msgs.map((m) => text(m.content)).join("\n")
  let out = { type: "text", text: "ok" }
  if (who === "cc") {
    const send = tools.find((t) => /^mcp__ouro-.*__send_message$/.test(t))
    const uses = msgs.flatMap((m) => Array.isArray(m.content) ? m.content : []), called = uses.filter((u) => u.type === "tool_use").map((u) => u.name)
    const last = uses.filter((u) => u.type === "tool_result").at(-1)
    if (called.some((c) => c.endsWith("__send_message"))) out = { type: "text", text: "THE AGENT ANSWERED: " + text(last?.content) }
    else if (all.includes(NONCE) && send) out = { type: "tool_use", name: send, input: { message: "Hello from Claude Code. The word is " + NONCE } }
    else if (all.includes(NONCE) && tools.includes("ToolSearch") && !called.includes("ToolSearch")) out = { type: "tool_use", name: "ToolSearch", input: { query: "select:mcp__ouro-" + process.env.AGENT + "__send_message", max_results: 5 } }
    else if (all.includes(NONCE)) out = { type: "text", text: "NO TOOL. result=" + text(last?.content) }
  } else {
    const heard = all.includes(NONCE), answer = heard ? "I am the agent, and backwards your word is " + [...NONCE].reverse().join("") : "ok"
    out = tools.includes("settle") ? { type: "tool_use", name: "settle", input: { answer, intent: "complete" } } : { type: "text", text: answer }
  }
  log({ who, url: q.url, stream: !!b.stream, model: b.model, ntools: tools.length, ouro: tools.filter((t) => /ouro/.test(t)).slice(0, 30), search: tools.includes("ToolSearch"), out })
  const id = "msg_" + Date.now(), stop = out.type === "tool_use" ? "tool_use" : "end_turn", block = out.type === "tool_use" ? { ...out, id: "toolu_" + Date.now() } : out
  const head = { id, type: "message", role: "assistant", model: b.model, stop_sequence: null, usage: { input_tokens: 10, output_tokens: 5 } }
  if (!b.stream) return json({ ...head, content: [block], stop_reason: stop })
  s.writeHead(200, { "content-type": "text/event-stream" })
  const ev = (t, o) => s.write(`event: ${t}\ndata: ${JSON.stringify({ type: t, ...o })}\n\n`)
  ev("message_start", { message: { ...head, content: [], stop_reason: null } })
  ev("content_block_start", { index: 0, content_block: block.type === "text" ? { type: "text", text: "" } : { ...block, input: {} } })
  ev("content_block_delta", { index: 0, delta: block.type === "text" ? { type: "text_delta", text: block.text } : { type: "input_json_delta", partial_json: JSON.stringify(block.input) } })
  ev("content_block_stop", { index: 0 }); ev("message_delta", { delta: { stop_reason: stop, stop_sequence: null }, usage: { output_tokens: 5 } }); ev("message_stop", {}); s.end()
}) }).listen(Number(process.env.PORT), "127.0.0.1")
