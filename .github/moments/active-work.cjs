// Synthetic senders walk the real HTTP transport, saved chat and whole-self tool. No live accounts or model calls.
const assert = require("node:assert/strict")
const fs = require("node:fs")
const os = require("node:os")
const path = require("node:path")
const { startA2AServer } = require("../../dist/a2a/server")
const { a2aPeerSessionId } = require("../../dist/a2a/config")
const { getSenseSessionPath } = require("../../dist/heart/session-path")
const { parseSessionEnvelope, loadSessionEnvelopeFile } = require("../../dist/heart/session-events")
const { openInboundJournal, INBOUND_OUTCOME_RETENTION_MS } = require("../../dist/senses/inbound-journal")
const { setAgentName } = require("../../dist/heart/identity")
const { sessionToolDefinitions } = require("../../dist/repertoire/tools-session")

const agentName = "synthetic-3795"
setAgentName(agentName)
const root = path.join(os.homedir(), "AgentBundles", `${agentName}.ouro`)
const out = process.argv[2]
assert(out, "pass an evidence directory")
fs.mkdirSync(out, { recursive: true })
fs.mkdirSync(root, { recursive: true })
fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({
  version: 2, enabled: true,
  humanFacing: { provider: "minimax", model: "stand-in" },
  agentFacing: { provider: "minimax", model: "stand-in" },
  phrases: { thinking: ["working"], tool: ["working"], followup: ["working"] },
}))
const rows = []
const tool = sessionToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")
assert(tool)
let server
let response
const files = new Map()
let started
let releaseStarted
function prepareWithdrawal() {
  started = new Promise((resolve) => { releaseStarted = resolve })
}
async function runner(input) {
  const file = getSenseSessionPath(agentName, a2aPeerSessionId(input.peerAgentId), "a2a", input.sessionKey, root)
  files.set(input.sessionKey, file)
  fs.mkdirSync(path.dirname(file), { recursive: true })
  const events = [...(fs.existsSync(file) ? loadSessionEnvelopeFile(file).events : []),
    { role: "user", content: input.message, provenance: { inbound: { messageId: `a2a:${input.inboundId}` } } }]
  if (input.message === "answer") events.push(
    { role: "assistant", toolCalls: [{ id: "finish", type: "function", function: { name: "settle", arguments: '{"answer":"Synthetic answer"}' } }] },
    { role: "tool", toolCallId: "finish", content: "(reply prepared; delivery unconfirmed)" },
  )
  fs.writeFileSync(file, JSON.stringify(parseSessionEnvelope({ version: 2, projection: {}, events })))
  if (input.message === "disconnect") response.destroy()
  if (input.message === "fail" || input.message === "disconnect") throw new Error("Synthetic provider unavailable")
  if (input.message === "withdraw") {
    releaseStarted()
    await new Promise((_, reject) => input.signal.addEventListener("abort", () => reject(input.signal.reason), { once: true }))
  }
  return { response: "Synthetic answer" }
}
async function serve() {
  server = await startA2AServer({ agentName, agentRoot: root, port: 0, turnRunner: runner })
  server.server.on("request", (_req, res) => { response = res })
}
async function rpc(method, params) {
  const result = await fetch(server.endpointUrl, { method: "POST", headers: { "content-type": "application/json" },
    body: JSON.stringify({ jsonrpc: "2.0", id: "synthetic", method, params }) })
  return result.json()
}
function send(chat, text, immediate = false) {
  return rpc("SendMessage", { message: { role: "ROLE_USER", messageId: `${chat}-${text}`, contextId: chat, parts: [{ text }] },
    configuration: { returnImmediately: immediate } })
}
async function until(check) {
  const deadline = Date.now() + 10000 // Chosen by #3795's synthetic trial, 2026-12-31: bounded local file/HTTP completion, not a runtime limit.
  while (!check()) {
    assert(Date.now() < deadline, "synthetic outcome did not reach the saved chat")
    await new Promise((resolve) => setTimeout(resolve, 20))
  }
}
function inbound(chat) { return loadSessionEnvelopeFile(files.get(chat)).events.find((event) => event.role === "user").provenance.inbound }
function answered(chat) { return loadSessionEnvelopeFile(files.get(chat)).events.filter((event) => event.role === "user").at(-1).provenance.inbound.answered }
async function check(label, present, absent) {
  const text = await tool.handler({}, { signin: async () => undefined })
  assert.equal(typeof text, "string")
  fs.writeFileSync(path.join(out, `${rows.length + 1}-active-work.txt`), text)
  for (const chat of present) assert(text.includes(`/a2a/${chat}: [active]`), `${label}: ${chat} missing`)
  for (const chat of absent) assert(!text.includes(`/a2a/${chat}: [active]`), `${label}: ${chat} still active`)
  rows.push({ label, present, absent, characters: text.length })
}
async function main() {
  await serve()
  assert((await send("finished", "answer")).result)
  await until(() => inbound("finished").answered)
  await check("finished terminal answer", [], ["finished"])
  assert((await send("visible-retry", "fail")).error)
  await until(() => inbound("visible-retry").ended)
  await check("visible failure still waiting", ["visible-retry"], ["finished"])
  assert((await send("visible-retry", "answer")).result)
  await until(() => loadSessionEnvelopeFile(files.get("visible-retry")).events.filter((event) => event.role === "user").at(-1).provenance.inbound.answered)
  await check("answered visible retry", [], ["finished", "visible-retry"])
  await assert.rejects(send("unreported", "disconnect"))
  assert((await send("unreported", "answer")).result)
  await until(() => answered("unreported"))
  const ignored = (await send("ignored", "fail", true)).result
  assert(ignored)
  await until(() => fs.readdirSync(path.join(root, "state", "senses", "a2a", "pending-inbound")).length === 0)
  assert((await send("ignored", "answer")).result)
  await until(() => answered("ignored"))
  await check("unrelated answer cannot hide unreported failure", ["unreported", "ignored"], ["visible-retry"])
  const fetched = (await send("fetched", "fail", true)).result
  await until(() => fs.readdirSync(path.join(root, "state", "senses", "a2a", "pending-inbound")).length === 0)
  const token = fetched.metadata.a2a.accessToken
  assert.equal((await rpc("GetTask", { id: fetched.id, accessToken: token })).result.status.state, "TASK_STATE_FAILED")
  await until(() => inbound("fetched").ended)
  assert((await send("fetched", "answer")).result)
  await until(() => answered("fetched"))
  await check("sender fetched failure then got an answer", ["unreported", "ignored"], ["fetched"])
  prepareWithdrawal()
  const withdrawn = (await send("withdrawn", "withdraw", true)).result
  await started
  await rpc("CancelTask", { id: withdrawn.id, accessToken: withdrawn.metadata.a2a.accessToken })
  await until(() => inbound("withdrawn").withdrawn)
  await check("withdrawal without another answer", ["unreported", "ignored"], ["withdrawn"])
  fs.mkdirSync(path.join(root, "friends"), { recursive: true })
  fs.mkdirSync(path.join(root, "awaiting"), { recursive: true })
  for (const trust of ["family", "friend", "acquaintance", "stranger"]) {
    fs.writeFileSync(path.join(root, "friends", `${trust}.json`), JSON.stringify({ id: trust, name: trust, trustLevel: trust }))
    fs.writeFileSync(path.join(root, "awaiting", `${trust}-return.md`), `---\ncondition: ${trust} synthetic promised return\nwake_at: 2027-01-01T09:00:00.000Z\nstatus: pending\nfiled_for_friend_id: ${trust}\n---\n`)
  }
  fs.writeFileSync(path.join(root, "awaiting", "own-return.md"), "---\ncondition: own synthetic promised return\nwake_at: 2027-01-01T09:00:00.000Z\nstatus: pending\n---\n")
  const beforeRestart = await tool.handler({}, { signin: async () => undefined })
  assert(beforeRestart.includes("family synthetic promised return (due 2027-01-01T09:00:00.000Z)"))
  assert(beforeRestart.includes("own synthetic promised return"))
  for (const trust of ["friend", "acquaintance", "stranger"]) assert(!beforeRestart.includes(`${trust} synthetic promised return`))
  await check("own and Family promises; lower trust private", ["unreported", "ignored"], ["withdrawn", "fetched", "finished"])
  await server.close()
  openInboundJournal(root, "a2a", { now: () => Date.now() + INBOUND_OUTCOME_RETENTION_MS + 1 })
  await serve()
  await check("restart after receipt expiry", ["unreported", "ignored"], ["visible-retry", "withdrawn", "fetched", "finished"])
  fs.writeFileSync(path.join(out, "results.json"), JSON.stringify(rows, null, 2))
  console.log("| Step | Retained | Excluded | Result |\n|---|---|---|---|")
  for (const row of rows) console.log(`| ${row.label} | ${row.present.join(", ") || "none"} | ${row.absent.join(", ") || "none"} | passed |`)
}
main().catch((error) => { console.error(error); process.exitCode = 1 }).finally(async () => { if (server) await server.close() })
