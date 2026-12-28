import { spawn } from "node:child_process"
import fs from "node:fs"
import http from "node:http"
import os from "node:os"
import path from "node:path"

const repo = path.resolve(import.meta.dirname, "..")
const root = path.join(os.homedir(), "AgentBundles", "stand-in.ouro")
const lock = path.join(root, "arc/flight-recorder/context-loss-sentinel/.write.lock")
const stateFile = path.join(root, "state/critical-health.json")
const out = path.join(repo, "trial-out")
fs.mkdirSync(out, { recursive: true })
const say = (...words) => console.log(new Date().toISOString(), ...words)
const sleep = (ms) => new Promise((done) => setTimeout(done, ms))

const turns = []
http.createServer((req, res) => {
  let body = ""
  req.on("data", (chunk) => { body += chunk })
  req.on("end", () => {
    const asked = body ? JSON.parse(body) : {}
    fs.appendFileSync(path.join(out, "model-requests.jsonl"), JSON.stringify({ at: new Date().toISOString(), url: req.url, asked }) + "\n")
    const done = { id: "r", object: "response", status: "completed", output: [], usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 } }
    if (!asked.stream) {
      res.setHeader("content-type", "application/json")
      return res.end(JSON.stringify(done))
    }
    const notes = [...new Set(JSON.stringify(asked.input).match(/health check[^"]{0,400}/gi) ?? [])]
    turns.push({ at: Date.now(), body: JSON.stringify(asked) })
    say("MODEL TURN", turns.length, "health text it was shown:", JSON.stringify(notes))
    const tools = (asked.tools ?? []).map((tool) => tool.name)
    const name = tools.includes("rest") ? "rest" : "settle"
    const args = name === "rest" ? JSON.stringify({ note: "read" }) : JSON.stringify({ answer: "ok", intent: "complete" })
    const item = { type: "function_call", id: `f${turns.length}`, call_id: `c${turns.length}`, name, arguments: args, status: "completed" }
    res.setHeader("content-type", "text/event-stream")
    for (const event of [
      { type: "response.output_item.added", output_index: 0, item: { ...item, arguments: "" } },
      { type: "response.function_call_arguments.delta", output_index: 0, item_id: item.id, delta: args },
      { type: "response.output_item.done", output_index: 0, item },
      { type: "response.completed", response: { ...done, output: [item] } },
    ]) res.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`)
    res.end()
  })
}).listen(18080, "127.0.0.1")

fs.mkdirSync(path.dirname(lock), { recursive: true })
fs.mkdirSync(path.join(root, "psyche"), { recursive: true })
for (const name of fs.readdirSync(path.join(repo, "SerpentGuide.ouro/psyche"))) {
  if (name.endsWith(".md")) fs.copyFileSync(path.join(repo, "SerpentGuide.ouro/psyche", name), path.join(root, "psyche", name))
}
const lane = { provider: "azure", model: "gpt-5" }
fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ version: 2, enabled: true, vault: { email: "stand-in@example.invalid", serverUrl: "http://127.0.0.1:1" }, humanFacing: lane, agentFacing: lane }))
fs.writeFileSync(lock, "")

let daemon
const log = fs.openSync(path.join(out, "daemon.log"), "a")
function start() {
  daemon = spawn(process.execPath, [path.join(repo, "dist/heart/daemon/daemon-entry.js")], {
    env: { ...process.env, NODE_OPTIONS: `--require ${path.join(repo, "trial/preload.cjs")}` },
    stdio: ["ignore", log, log],
  })
  daemon.on("exit", (code, signal) => say("daemon", "exited", code, signal))
  say("daemon started")
}
async function restart() {
  const old = daemon
  const gone = new Promise((done) => old.once("exit", done))
  old.kill("SIGTERM")
  const force = setTimeout(() => old.kill("SIGKILL"), 20_000)
  await gone
  clearTimeout(force)
  start()
}
const state = () => { try { return JSON.parse(fs.readFileSync(stateFile, "utf8")) } catch { return null } }
const notes = () => {
  const found = new Map()
  const walk = (dir) => {
    for (const entry of fs.existsSync(dir) ? fs.readdirSync(dir, { withFileTypes: true }) : []) {
      const file = path.join(dir, entry.name)
      if (entry.isDirectory()) walk(file)
      else if (/critical-health/.test(entry.name) || (entry.name.endsWith(".json") && fs.readFileSync(file, "utf8").includes("ouro-daemon-health"))) found.set(path.relative(root, file), fs.readFileSync(file, "utf8"))
    }
  }
  walk(path.join(root, "state/pending"))
  return found
}
const seen = new Set()
let shown = ""
async function watch(minutes, until) {
  const end = Date.now() + minutes * 60_000
  while (Date.now() < end) {
    const now = JSON.stringify(state())
    if (now !== shown) { say("STATE", now); shown = now }
    for (const [file, text] of notes()) if (!seen.has(file)) { seen.add(file); say("NOTE FILE", file, text) }
    if (daemon.exitCode !== null || daemon.signalCode !== null) throw new Error("the daemon died")
    if (until?.()) return true
    await sleep(2_000)
  }
  return !until
}
const results = []
const check = (what, ok) => { results.push(ok); say(ok ? "PASS" : "FAIL", what) }
const told = () => Object.values(state()?.incidents ?? {}).some((incident) => incident.toldAt)
const turnsWith = (text, since = 0) => turns.filter((turn) => turn.at >= since && turn.body.includes(text)).length

try {
  start()
  check("a critical result is recorded", await watch(6, () => Object.keys(state()?.incidents ?? {}).length > 0))
  if (!results[0]) throw new Error("nothing was recorded, so the rest can't be tried")
  const first = JSON.stringify(Object.fromEntries(Object.entries(state()?.incidents ?? {}).map(([name, incident]) => [name, incident.since])))
  say("start times", first)
  await watch(4)
  check("nothing told early", !told())
  await restart()
  check("told after 15 minutes", await watch(16, told))
  for (const [name, since] of Object.entries(JSON.parse(first))) check(`${name} kept its start time over a restart`, state()?.incidents[name]?.since === since)
  await watch(2)
  const afterTold = Object.keys(state()?.incidents ?? {}).length
  const wakes = state()?.wakes
  await restart()
  await watch(4)
  check("no second wake after another restart", state()?.wakes === wakes)
  say("incidents", afterTold, "wakes", wakes)
  fs.rmSync(lock, { force: true })
  say("lock removed")
  const repaired = Date.now()
  check("cleared", await watch(8, () => state() && Object.keys(state().incidents).length === 0))
  await watch(2)
  check("one more wake for the clear", state()?.wakes === wakes + 1)
  say("model turns", turns.length, "naming the Sentinel:", turnsWith("Sentinel"), "after the repair:", turnsWith("Sentinel", repaired))
} catch (error) {
  check(String(error), false)
}
daemon.kill("SIGTERM")
await sleep(5_000)
process.exit(results.every(Boolean) ? 0 : 1)
