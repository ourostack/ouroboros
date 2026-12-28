import { spawn } from "node:child_process"
import fs from "node:fs"
import http from "node:http"
import os from "node:os"
import path from "node:path"

const [oldDist, newDist] = process.argv.slice(2).map((dir) => path.resolve(dir))
const here = import.meta.dirname
const out = path.resolve(here, "../trial-out")
fs.mkdirSync(out, { recursive: true })
const say = (...words) => console.log(new Date().toISOString(), ...words)
const sleep = (ms) => new Promise((done) => setTimeout(done, ms))
const results = []
const check = (what, ok) => { results.push(ok); say(ok ? "PASS" : "FAIL", what) }

http.createServer((req, res) => {
  let body = ""
  req.on("data", (chunk) => { body += chunk })
  req.on("end", () => {
    const asked = body ? JSON.parse(body) : {}
    const done = { id: "r", object: "response", status: "completed", output: [], usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 } }
    if (!asked.stream) { res.setHeader("content-type", "application/json"); return res.end(JSON.stringify(done)) }
    const name = (asked.tools ?? []).some((tool) => tool.name === "rest") ? "rest" : "settle"
    const args = name === "rest" ? JSON.stringify({ note: "read" }) : JSON.stringify({ answer: "ok", intent: "complete" })
    const item = { type: "function_call", id: "f", call_id: "c", name, arguments: args, status: "completed" }
    res.setHeader("content-type", "text/event-stream")
    for (const event of [
      { type: "response.output_item.added", output_index: 0, item: { ...item, arguments: "" } },
      { type: "response.function_call_arguments.delta", output_index: 0, item_id: "f", delta: args },
      { type: "response.output_item.done", output_index: 0, item },
      { type: "response.completed", response: { ...done, output: [item] } },
    ]) res.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`)
    res.end()
  })
}).listen(18080, "127.0.0.1")

const bundle = (name) => path.join(os.homedir(), "AgentBundles", `${name}.ouro`)
const sentinel = (name) => path.join(bundle(name), "arc/flight-recorder/context-loss-sentinel")
const lockOf = (name) => path.join(sentinel(name), ".write.lock")
const age = (file) => { const old = new Date("2026-12-10T14:33:00Z"); fs.utimesSync(file, old, old) }
const locks = {
  "no-lock": null,
  "old-empty": (file) => { fs.writeFileSync(file, ""); age(file) },
  "old-zero-bytes": (file) => { fs.writeFileSync(file, Buffer.alloc(8)); age(file) },
  "old-unreadable": (file) => { fs.writeFileSync(file, "1\n"); age(file); fs.chmodSync(file, 0o000) },
  "fresh-empty": (file) => fs.writeFileSync(file, ""),
  "live-owner": (file) => fs.writeFileSync(file, `${process.pid}\n`),
  "replaced": (file) => { fs.writeFileSync(file, ""); age(file) },
}
const psyche = path.resolve(oldDist, "../SerpentGuide.ouro/psyche")
const lane = { provider: "azure", model: "gpt-5" }
for (const [name, make] of Object.entries(locks)) {
  fs.mkdirSync(sentinel(name), { recursive: true })
  fs.mkdirSync(path.join(bundle(name), "psyche"), { recursive: true })
  for (const file of fs.readdirSync(psyche)) if (file.endsWith(".md")) fs.copyFileSync(path.join(psyche, file), path.join(bundle(name), "psyche", file))
  fs.writeFileSync(path.join(bundle(name), "agent.json"), JSON.stringify({ version: 2, enabled: true, vault: { email: "stand-in@example.invalid", serverUrl: "http://127.0.0.1:1" }, humanFacing: lane, agentFacing: lane }))
  make?.(lockOf(name))
}
const print = (name) => {
  if (!fs.existsSync(lockOf(name))) return "none"
  const { ino, size, mtimeMs, mode } = fs.statSync(lockOf(name))
  return JSON.stringify({ ino, size, mtimeMs, mode })
}
const receipt = (name) => {
  const file = path.join(sentinel(name), "latest.json")
  if (!fs.existsSync(file)) return null
  const { id, generatedAt, verdict } = JSON.parse(fs.readFileSync(file, "utf8"))
  return { id, generatedAt, verdict }
}

let daemon
function start(dist, label) {
  const log = fs.openSync(path.join(out, `daemon-${label}.log`), "a")
  daemon = spawn(process.execPath, [path.join(dist, "heart/daemon/daemon-entry.js")], {
    env: { ...process.env, NODE_OPTIONS: `--require ${path.join(here, "preload.cjs")}` },
    stdio: ["ignore", log, log],
  })
  daemon.on("exit", (code, signal) => say(label, "daemon exited", code, signal))
  say(label, "daemon started from", dist)
}
async function stop() {
  if (daemon.exitCode !== null || daemon.signalCode !== null) return
  const gone = new Promise((done) => daemon.once("exit", done))
  daemon.kill("SIGTERM")
  const force = setTimeout(() => daemon.kill("SIGKILL"), 20_000)
  await gone
  clearTimeout(force)
}
const running = () => daemon.exitCode === null && daemon.signalCode === null
const names = Object.keys(locks)

try {
  start(oldDist, "old")
  for (let i = 0; i < 48 && !receipt("no-lock"); i++) await sleep(5_000)
  await sleep(120_000)
  check("old: the daemon is still running", running())
  check("old: writes a receipt where there is no lock", receipt("no-lock") !== null)
  for (const name of names.slice(1)) check(`old: ${name} has no receipt`, receipt(name) === null)
  await stop()

  const before = Object.fromEntries(names.map((name) => [name, print(name)]))
  if (before["fresh-empty"] !== "none") { const now = new Date(); fs.utimesSync(lockOf("fresh-empty"), now, now); before["fresh-empty"] = print("fresh-empty") }
  const updated = Date.now()
  start(newDist, "new")
  const swap = setInterval(() => {
    fs.writeFileSync(`${lockOf("replaced")}.next`, `${process.pid}\n`)
    fs.renameSync(`${lockOf("replaced")}.next`, lockOf("replaced"))
    before.replaced = print("replaced")
  }, 50)
  for (let i = 0; i < 48 && !names.every((name) => receipt(name)); i++) await sleep(5_000)
  const first = Object.fromEntries(names.map((name) => [name, receipt(name)]))
  await sleep(120_000)
  clearInterval(swap)
  check("new: the daemon is still running", running())
  for (const name of names) {
    say(name, "receipt", JSON.stringify(receipt(name)), "lock", print(name))
    check(`new: ${name} has a receipt written after the update`, first[name] !== null && Date.parse(first[name].generatedAt) >= updated)
    check(`new: ${name} left the lock file as it was`, print(name) === before[name])
  }
  await stop()
  const log = fs.readFileSync(path.join(os.homedir(), ".ouro-cli/daemon/logs/daemon.ndjson"), { encoding: "utf8", flag: "a+" }) 
  const timeouts = log.split("\n").filter((line) => line.includes("Sentinel lock timed out")).map((line) => { try { return Date.parse(JSON.parse(line).ts) } catch { return 0 } })
  say("lock timeouts logged: before the update", timeouts.filter((at) => at < updated).length, "after", timeouts.filter((at) => at >= updated).length)
} catch (error) {
  check(String(error), false)
  if (running()) await stop()
}

const root = bundle("overlap")
fs.mkdirSync(sentinel("overlap"), { recursive: true })
locks["old-empty"](lockOf("overlap"))
const lockBefore = print("overlap")
const writers = [1, 2, 3, 4, 5, 6].map((who) => new Promise((done) => {
  const child = spawn(process.execPath, [path.join(here, "writer.cjs"), newDist, root, String(who), "60"], { stdio: ["ignore", "ignore", "pipe"] })
  let error = ""
  child.stderr.on("data", (chunk) => { error += chunk })
  child.on("exit", (code) => { if (code) say("writer", who, error.slice(0, 2000)); done(code) })
}))
let reads = 0
const bad = new Set()
let finished = false
const reading = (async () => {
  while (!finished) {
    for (const name of ["latest.json", "latest-ready.json"]) {
      const file = path.join(sentinel("overlap"), name)
      if (!fs.existsSync(file)) continue
      try { JSON.parse(fs.readFileSync(file, "utf8")); reads++ } catch (error) { bad.add(`${name}: ${error}`) }
    }
    await sleep(1)
  }
})()
const codes = await Promise.all(writers)
finished = true
await reading
check("overlap: all six writers finished", codes.every((code) => code === 0))
check(`overlap: ${reads} reads of the latest receipts, none torn ${JSON.stringify([...bad].slice(0, 3))}`, reads > 0 && bad.size === 0)
const files = fs.readdirSync(path.join(sentinel("overlap"), "receipts"))
const torn = files.filter((file) => { try { JSON.parse(fs.readFileSync(path.join(sentinel("overlap"), "receipts", file), "utf8")); return !file.endsWith(".json") } catch { return true } })
check(`overlap: ${files.length} of 360 receipts kept, none torn or left half-made ${JSON.stringify(torn.slice(0, 3))}`, files.length === 360 && torn.length === 0)
const lines = fs.readdirSync(path.join(sentinel("overlap"), "history")).flatMap((file) => fs.readFileSync(path.join(sentinel("overlap"), "history", file), "utf8").trim().split("\n"))
check(`overlap: ${lines.length} history lines, all whole`, lines.length === 360 && lines.every((line) => { try { return Boolean(JSON.parse(line).id) } catch { return false } }))
const last = spawn(process.execPath, [path.join(here, "writer.cjs"), newDist, root, "9", "1"], { stdio: "inherit" })
await new Promise((done) => last.on("exit", done))
check("overlap: the next refresh is the latest", receipt("overlap")?.id === "w9-0000")
check("overlap: the lock file was left as it was", print("overlap") === lockBefore)
say(results.filter(Boolean).length, "of", results.length, "passed")
process.exit(results.every(Boolean) ? 0 : 1)
