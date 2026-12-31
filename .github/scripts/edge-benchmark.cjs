#!/usr/bin/env node
// Edge benchmark: how lean the harness is on the host it runs on.
//
// It installs the packed @ouro.bot/cli the way a small host would, without
// dev or optional packages (or measures a built checkout), then measures, per host:
//   install     bytes on disk, files and packages of that edge install
//   cli         `ouro --version`: wall time, peak RSS, modules loaded
//   daemon      an agentless daemon: time to its socket, idle RSS, modules
//   stack       a daemon with one agent (fake vault, fake provider), idle
//   turn        one operator message through that stack: time to the first
//               model request, time until the stack goes quiet, peak memory
// Every number is "lower is better". The report compares a run with a
// baseline run (or the median of several) and says which numbers moved. Given a
// baseline build too, `run` measures both in the same process on the same
// machine, alternating between them, so how fast the machine happens to be
// cancels out of the comparison.
//
//   node .github/scripts/edge-benchmark.cjs run --tarball <tgz> --out result.json
//   node .github/scripts/edge-benchmark.cjs run --root <built checkout> --out result.json
//   node .github/scripts/edge-benchmark.cjs run --tarball <head.tgz> --out head.json --baseline-tarball <base.tgz> --baseline-out base.json
//   node .github/scripts/edge-benchmark.cjs report --current result.json [--baseline base.json] [--summary file]
const fs = require("fs")
const http = require("http")
const os = require("os")
const path = require("path")
const { spawn, spawnSync } = require("child_process")
const { isChangeNotePath } = require("../../scripts/release-paths.cjs")

const PRELOAD = path.join(__dirname, "edge-benchmark-preload.cjs")
const CLI_RUNNER = path.join(__dirname, "edge-benchmark-cli.cjs")
const AGENT = "edgebench"
const VAULT_EMAIL = "edgebench@ouro.bot"
const VAULT_SECRET = "Benchmark1!"
const MODEL = "claude-sonnet-4.6"
const FAKES = new Set(["bw", "security", "secret-tool"])

// Compare the exact trees pack uses. A rename out of the CLI must expose its deleted path too.
function mergeDiff() {
  if (spawnSync("git", ["rev-parse", "--verify", "HEAD^2"]).status !== 0) return ""
  const diff = spawnSync("git", ["diff", "--name-only", "-z", "--no-renames", "--ignore-submodules=none", "HEAD^1", "HEAD", "--"], { encoding: "utf8" })
  return diff.status === 0 ? diff.stdout : ""
}

/** Whether a change touches nothing the package is made from, nor the benchmark itself. */
function nothingPacked(changedFiles, diff = mergeDiff()) {
  if (!diff.endsWith("\0")) return false
  const paths = diff.slice(0, -1).split("\0")
  // If a build ever reads one of these folders, the packages' digests differ and the measuring goes ahead.
  const unpacked = (file) => /^(engine|docs|\.github\/workflows)\//.test(file) || isChangeNotePath(file)
  return paths.length === changedFiles && paths.every((file) => unpacked(file) && file !== ".github/workflows/edge-benchmark.yml")
}

// ── pure helpers (unit-tested) ─────────────────────────────────────────────

function parseArgs(argv) {
  const [command, ...rest] = argv
  const options = { command, runs: 5, idleSeconds: 20, turnQuietMs: 3000, turnTimeoutMs: 90_000 }
  const numeric = new Set(["runs", "idleSeconds", "turnQuietMs", "turnTimeoutMs"])
  for (let index = 0; index < rest.length; index += 1) {
    const flag = rest[index]
    if (!flag.startsWith("--")) throw new Error(`unexpected argument: ${flag}`)
    const key = flag.slice(2).replace(/-([a-z])/g, (_, letter) => letter.toUpperCase())
    const value = rest[index + 1]
    if (value === undefined || value.startsWith("--")) throw new Error(`${flag} needs a value`)
    options[key] = numeric.has(key) ? Number(value) : value
    index += 1
  }
  return options
}

/**
 * The order the sides take turns in, for one round: forward on even rounds, backward on odd ones (ABBA), so neither
 * side always goes first while the machine warms up or a neighbour gets busy.
 */
function interleaveOrder(round, count) {
  const order = Array.from({ length: count }, (_, index) => index)
  return round % 2 ? order.reverse() : order
}

/** What `run` measures: the change, and the baseline build beside it when one is given (baseline first). */
function runSides(options) {
  if (!options.out) throw new Error("--out is required")
  if (!options.tarball === !options.root) throw new Error("give exactly one of --tarball or --root")
  const current = { name: "current", tarball: options.tarball, root: options.root, out: options.out }
  if (!options.baselineTarball && !options.baselineRoot && !options.baselineOut) return [current]
  if (!options.baselineTarball === !options.baselineRoot) throw new Error("give exactly one of --baseline-tarball or --baseline-root")
  if (!options.baselineOut) throw new Error("--baseline-out is required")
  return [{ name: "baseline", tarball: options.baselineTarball, root: options.baselineRoot, out: options.baselineOut }, current]
}

/** `<dir>/daemon.sock`, or an error when it is longer than a Unix socket path may be (103 bytes on macOS). */
function unixSocketPath(dir) {
  const socket = path.join(dir, "daemon.sock")
  const bytes = Buffer.byteLength(socket)
  if (bytes > 103) throw new Error(`socket path is ${bytes} bytes, more than a Unix socket allows (103): ${socket}`)
  return socket
}

/** The lowest finite value: memory a build needs is in every reading, and a noisy reading only adds to it. */
function lowest(values) {
  const finite = values.filter((value) => Number.isFinite(value))
  return finite.length ? Math.min(...finite) : null
}

function median(values) {
  const sorted = values.filter((value) => Number.isFinite(value)).sort((a, b) => a - b)
  if (sorted.length === 0) return null
  const middle = Math.floor(sorted.length / 2)
  return sorted.length % 2 ? sorted[middle] : Math.round((sorted[middle - 1] + sorted[middle]) / 2)
}

/** `ps -A -o pid=,ppid=,rss=,args=` output → Map(pid → { ppid, rssKb, args }). */
function parsePsTable(text) {
  const table = new Map()
  for (const line of text.split("\n")) {
    const match = /^\s*(\d+)\s+(\d+)\s+(\d+)\s?(.*)$/.exec(line)
    if (match) table.set(Number(match[1]), { ppid: Number(match[2]), rssKb: Number(match[3]), args: match[4].trim() })
  }
  return table
}

/** A short name for a process: the script node runs, or the program. */
function processRole(args) {
  const words = String(args || "").split(/\s+/).filter(Boolean)
  const script = words.find((word, index) => index > 0 && /\.(c|m)?js$/.test(word))
  return path.basename(script || words[0] || "?")
}

/** Every pid in the tree rooted at `root`, the root first. */
function treePids(table, root) {
  if (!table.has(root)) return []
  const children = new Map()
  for (const [pid, row] of table) {
    if (!children.has(row.ppid)) children.set(row.ppid, [])
    children.get(row.ppid).push(pid)
  }
  const pids = []
  const queue = [root]
  while (queue.length) {
    const pid = queue.shift()
    pids.push(pid)
    queue.push(...(children.get(pid) || []))
  }
  return pids
}

/** `/proc/<pid>/smaps_rollup` or `/proc/<pid>/status` text → the kB value of `field`. */
function procField(text, field) {
  const match = new RegExp(`^${field}:\\s+(\\d+)\\s*kB`, "m").exec(text)
  return match ? Number(match[1]) : null
}

/** The last snapshot of each pid from the preload's JSON lines. */
function latestSnapshots(lines, when) {
  const byPid = new Map()
  for (const line of lines) {
    if (!line.trim()) continue
    let record
    try { record = JSON.parse(line) } catch { continue }
    if (when && record.when !== when) continue
    byPid.set(record.pid, record)
  }
  return [...byPid.values()]
}

function topPackages(byPackage, count = 12) {
  return Object.entries(byPackage || {})
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .slice(0, count)
    .map(([name, modules]) => ({ name, modules }))
}

const METRICS = [
  ["install.bytes", "install size", "bytes"],
  ["install.files", "install files", "count"],
  ["install.packages", "install packages", "count"],
  ["cli.wallMs", "`ouro --version` wall time (median)", "ms"],
  ["cli.maxRssKb", "`ouro --version` peak RSS", "kB"],
  ["cli.modules", "`ouro --version` modules loaded", "count"],
  ["daemon.readyMs", "daemon (no agents) time to socket (median of 3)", "ms"],
  ["daemon.processes", "daemon (no agents) processes", "count"],
  ["daemon.idleRssKb", "daemon (no agents) idle RSS", "kB"],
  ["daemon.idlePssKb", "daemon (no agents) idle PSS", "kB"],
  ["daemon.modules", "daemon (no agents) modules loaded", "count"],
  ["stack.upMs", "one-agent stack: `ouro up` wall time", "ms"],
  ["stack.vaultCalls", "one-agent stack: vault CLI runs during `ouro up`", "count"],
  ["stack.vaultLogins", "one-agent stack: vault logins during `ouro up`", "count"],
  ["stack.vaultSyncs", "one-agent stack: vault syncs during `ouro up`", "count"],
  ["stack.processes", "one-agent stack: processes", "count"],
  ["stack.idleRssKb", "one-agent stack: idle RSS, all processes", "kB"],
  ["stack.idlePssKb", "one-agent stack: idle PSS, all processes", "kB"],
  ["stack.modules", "one-agent stack: modules loaded, all processes", "count"],
  ["turn.firstRequestMs", "turn: message to first model request", "ms"],
  ["turn.settledMs", "turn: message to quiet", "ms"],
  ["turn.modelRequests", "turn: model requests", "count"],
  ["turn.vaultCalls", "turn: vault CLI runs", "count"],
  ["turn.vaultLogins", "turn: vault logins", "count"],
  ["turn.vaultSyncs", "turn: vault syncs", "count"],
  ["turn.peakProcesses", "turn: peak processes", "count"],
  ["turn.peakRssKb", "turn: peak RSS, all processes", "kB"],
  ["turn.peakPssKb", "turn: peak PSS, all processes", "kB"],
]

/**
 * One baseline from several of main's runs: each metric's median across them, so a single fast or slow main run (two
 * linux-arm64 pushes on 2026-11-23 measured 96 and 102 ms where every other run read 162-184 ms) cannot become the
 * number every pull request is held to.
 */
function medianBaseline(results) {
  const merged = { host: results[0]?.host }
  const errors = results.flatMap(measurementErrors)
  if (errors.length) merged.errors = errors
  for (const [key] of METRICS) {
    const value = median(results.map((result) => metricValue(result, key)))
    if (value === null) continue
    const parts = key.split(".")
    let node = merged
    for (const part of parts.slice(0, -1)) node = node[part] ??= {}
    node[parts[parts.length - 1]] = value
  }
  return merged
}

function readBaseline(location) {
  if (!location || !fs.existsSync(location)) return null
  if (!fs.statSync(location).isDirectory()) {
    const result = JSON.parse(fs.readFileSync(location, "utf8"))
    return { ...result, errors: measurementErrors(result) }
  }
  const files = fs.readdirSync(location, { recursive: true }).filter((name) => String(name).endsWith(".json"))
  if (files.length === 0) return null
  return medianBaseline(files.map((name) => JSON.parse(fs.readFileSync(path.join(location, String(name)), "utf8"))))
}

function metricValue(result, key) {
  const value = key.split(".").reduce((node, part) => (node && typeof node === "object" ? node[part] : undefined), result)
  return typeof value === "number" && Number.isFinite(value) ? value : null
}

function formatValue(value, unit) {
  if (value === null) return "—"
  if (unit === "bytes") return `${(value / 1024 / 1024).toFixed(1)} MiB`
  if (unit === "kB") return `${(value / 1024).toFixed(1)} MiB`
  if (unit === "ms") return value >= 10_000 ? `${(value / 1000).toFixed(1)} s` : `${Math.round(value)} ms`
  return String(value)
}

/** Rows of { key, label, current, baseline, delta } and the markdown report. */
function compare(current, baseline) {
  const rows = METRICS.map(([key, label, unit]) => {
    const now = metricValue(current, key)
    const before = baseline ? metricValue(baseline, key) : null
    const delta = now !== null && before !== null && before !== 0 ? (now - before) / before : null
    return { key, label, unit, current: now, baseline: before, delta }
  })
  return rows
}

/**
 * The ratchet: how much worse than main a pull request may make each metric before the job fails, as a fraction of
 * main's value, or null where the metric is too noisy on that host to gate. Calibrated on main's run-to-run spread
 * (eight runs, 2026-11-10): counts never vary; install size and Linux idle memory vary under 3% (idle PSS reached 3.1% on 2026-11-17); timings vary 7-12% on
 * linux-arm64 but 24-140% on linux-x64 and macOS, and macOS memory up to 31%; macOS turn peak processes flip 2/3.
 */
const COUNTS = ["install.packages", "daemon.processes", "stack.processes", "stack.vaultCalls", "stack.vaultLogins", "stack.vaultSyncs", "turn.modelRequests", "turn.vaultCalls", "turn.vaultLogins", "turn.vaultSyncs"]
const MODULES = ["cli.modules", "daemon.modules", "stack.modules"]
const MEMORY = ["cli.maxRssKb", "daemon.idleRssKb", "daemon.idlePssKb", "stack.idleRssKb", "stack.idlePssKb", "turn.peakRssKb", "turn.peakPssKb"]
const TURN_PEAKS = ["turn.peakRssKb", "turn.peakPssKb"]
const TIMINGS = ["cli.wallMs", "daemon.readyMs", "stack.upMs", "turn.firstRequestMs", "turn.settledMs"]

function ratchetLimit(key, host) {
  const linux = host?.platform === "linux"
  if (COUNTS.includes(key)) return 0
  // A short-lived child is sometimes caught by the sampler on macOS (2 or 3 between identical main runs), and one
  // more than main's 4 read on linux-arm64 for a change that starts no process (#1938; the cause is unmeasured).
  // A quarter lets a peak of 4 read 5; a process that stays shows up in stack.processes, which has no allowance.
  if (key === "turn.peakProcesses") return linux ? 0.25 : null
  if (MODULES.includes(key)) return 0.01
  if (key === "install.bytes") return 0.02
  // The turn's peak is a 100 ms sample of a tree that briefly holds a second process, so whether the sampler lands on
  // it moves the peak by ~16 MiB (9%) between identical builds (four linux-arm64 runs on 2026-11-17).
  if (TURN_PEAKS.includes(key)) return linux ? 0.2 : null
  if (MEMORY.includes(key)) return linux ? 0.05 : null
  if (TIMINGS.includes(key)) return linux && host?.arch === "arm64" ? 0.25 : null
  return null
}

/** Metrics this run made worse than the baseline by more than the ratchet allows. */
function ratchetViolations(current, baseline) {
  if (!baseline) return []
  return compare(current, baseline).flatMap((row) => {
    const limit = ratchetLimit(row.key, current.host)
    if (limit === null || row.current === null || row.baseline === null) return []
    return row.current > row.baseline * (1 + limit) ? [{ ...row, limit }] : []
  })
}

function comparisonProblem(current, baseline) {
  if (!baseline) return "Missing baseline. Pass the base run's JSON file with --baseline."
  if (current.errors?.length || baseline.errors?.length) return "Fix the failed scenarios before comparing the runs."
  const rows = compare(current, baseline).filter((row) =>
    ratchetLimit(row.key, current.host) !== null && (row.current !== null || row.baseline !== null))
  if (!rows.length) return "No metrics to check. Measure both builds on the same host."
  const missing = rows.find((row) => row.current === null || row.baseline === null)
  if (missing) return `Missing ${missing.label} in the ${missing.current === null ? "current run" : "baseline"}. Measure both builds again.`
  return null
}

function timingScenarios(current, baseline) {
  if (comparisonProblem(current, baseline)) return []
  const violations = ratchetViolations(current, baseline)
  if (!violations.length || violations.some((row) => !TIMINGS.includes(row.key))) return []
  return [...new Set(violations.map(({ key }) => key.startsWith("turn.") ? "stack" : key.split(".")[0]))]
}

/** One paired confirmation, only for complete timing-only failures (#4775). Never retry a failed workload. */
async function confirmTimings(current, baseline, take) {
  const scenarios = timingScenarios(current, baseline)
  if (!scenarios.length) return null
  try {
    const [repeatBaseline, repeatCurrent] = await take(scenarios)
    return { scenarios, initialBaseline: baseline, baseline: repeatBaseline, current: repeatCurrent }
  } catch (error) {
    const message = `timing confirmation: ${error instanceof Error ? error.message : String(error)}`
    process.stderr.write(`edge-benchmark: ${message}\n`)
    return { scenarios, initialBaseline: baseline, current: { errors: [message] }, baseline: { errors: [message] } }
  }
}

function timingConfirmationProblem(current, baseline, confirmation) {
  if (!baseline) return "Missing the initial timing baseline. Measure both builds again."
  const scenarios = timingScenarios(current, baseline)
  if (!scenarios.length) return "The initial measurement is not a complete timing-only regression."
  if (!Array.isArray(confirmation.scenarios) || JSON.stringify(confirmation.scenarios) !== JSON.stringify(scenarios)) {
    return "Timing confirmation scenarios do not match the initial regressions. Measure both builds again."
  }
  if (!confirmation.current || !confirmation.baseline) return "Missing a timing confirmation result. Measure both builds again."
  if (confirmation.current.errors?.length || confirmation.baseline.errors?.length) return "Fix the failed scenarios before comparing the runs."
  for (const row of ratchetViolations(current, baseline)) {
    for (const [name, result] of [["current run", confirmation.current], ["baseline", confirmation.baseline]]) {
      if (metricValue(result, row.key) === null) return `Missing ${row.label} in the confirmation ${name}. Measure both builds again.`
    }
  }
  return null
}

function measurementErrors(result) {
  const errors = [...(result.errors ?? [])]
  const confirmation = result.timingConfirmation
  if (confirmation) {
    const problem = timingConfirmationProblem(result, confirmation.initialBaseline, confirmation)
    if (problem) errors.push(`timing confirmation: ${problem}`)
    for (const [name, repeat] of [["current", confirmation.current], ["baseline", confirmation.baseline]]) {
      for (const error of repeat?.errors ?? []) errors.push(`timing confirmation ${name}: ${error}`)
    }
  }
  return errors
}

function sameBaseline(left, right) {
  return left && right
    && left.host?.platform === right.host?.platform && left.host?.arch === right.host?.arch
    && METRICS.every(([key]) => metricValue(left, key) === metricValue(right, key))
}

function renderRatchet(violations, accepted) {
  if (violations.length === 0) return "**Ratchet: holds.** Nothing got worse than main beyond its noise allowance.\n"
  const lines = [
    accepted
      ? `**Ratchet: ${violations.length} regression${violations.length === 1 ? "" : "s"} accepted** (${accepted}).`
      : `**Ratchet: ${violations.length} regression${violations.length === 1 ? "" : "s"}.** Make it lean again, or label the pull request \`edge-benchmark-regression-accepted\` and say why in its description.`,
    "",
    ...violations.map((row) => `- ${row.label}: ${formatValue(row.baseline, row.unit)} → ${formatValue(row.current, row.unit)} (allowed ${row.limit === 0 ? "no increase" : `+${Math.round(row.limit * 100)}%`})`),
  ]
  return `${lines.join("\n")}\n`
}

function deltaText(delta) {
  if (delta === null) return ""
  const percent = (delta * 100).toFixed(1)
  if (Math.abs(delta) < 0.005) return "±0%"
  return delta < 0 ? `**${percent}%** 🟢` : `+${percent}% 🔺`
}

function renderReport(current, baseline, baselineLabel) {
  const rows = compare(current, baseline)
  const host = current.host || {}
  const lines = [
    `### Edge benchmark: ${host.platform}-${host.arch}${host.memoryCapMiB ? `, ${host.memoryCapMiB} MiB memory cap` : ""}`,
    "",
    `Node ${host.node}, ${host.cpus} × ${host.cpuModel || "cpu"}, ${formatValue(host.totalMemBytes, "bytes")} RAM. ` +
      `Package ${current.package?.version ?? "?"}${current.package?.source ? ` (${current.package.source}${current.install?.omit ? `, installed with ${current.install.omit}` : ""})` : ""}. ` +
      (baseline ? `Compared with ${baselineLabel || "the baseline"}.` : "No baseline yet."),
    "",
    "| Metric (lower is better) | This run | Baseline | Change |",
    "| --- | ---: | ---: | ---: |",
    ...rows.map((row) => `| ${row.label} | ${formatValue(row.current, row.unit)} | ${formatValue(row.baseline, row.unit)} | ${deltaText(row.delta)} |`),
  ]
  const loads = [
    ["`ouro --version`", current.cli?.topPackages],
    ["the agentless daemon", current.daemon?.topPackages],
    ...(current.stack?.roles ?? []).map((role) => [`the one-agent stack's ${role.role} (idle)`, role.topPackages]),
    ...(current.turn?.moduleRoles ?? []).map((role) => [`${role.role} after the turn`, role.topPackages]),
  ].filter(([, packages]) => packages?.length)
  if (loads.length) {
    lines.push("", "<details><summary>What each process loads (modules per package)</summary>", "")
    for (const [label, packages] of loads) lines.push(`- ${label}: ${packages.map((entry) => `${entry.name} ${entry.modules}`).join(" · ")}`)
    lines.push("", "</details>")
  }
  if (current.errors?.length) {
    lines.push("", "**Scenario errors:**", ...current.errors.map((error) => `- ${error}`))
  }
  if (baseline?.errors?.length) {
    lines.push("", "**Baseline scenario errors:**", ...baseline.errors.map((error) => `- ${error}`))
  }
  return `${lines.join("\n")}\n`
}

// ── measurement ─────────────────────────────────────────────────────────────

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

/**
 * How often the socket is looked for. At the 50 ms default a daemon that is ready at 150 ms reads 150 or 200 ms depending
 * on where it lands between looks, and that one step is +33%, past the 25% ratchet, with no change to the daemon.
 */
const SOCKET_POLL_MS = 5

async function waitFor(predicate, timeoutMs, intervalMs = 50) {
  const started = Date.now()
  while (Date.now() - started < timeoutMs) {
    if (await predicate()) return Date.now() - started
    await sleep(intervalMs)
  }
  return null
}

function readProc(pid, file) {
  try { return fs.readFileSync(`/proc/${pid}/${file}`, "utf8") } catch { return null }
}

function psTable() {
  return parsePsTable(spawnSync("ps", ["-A", "-o", "pid=,ppid=,rss=,args="], { encoding: "utf8" }).stdout || "")
}

/**
 * Memory of the process tree rooted at `root`, leaving out the benchmark's own
 * fakes (any process whose command line contains `exclude`). PSS and anonymous
 * RSS are Linux-only.
 */
function treeMemory(root, exclude) {
  const table = psTable()
  const pids = treePids(table, root).filter((pid) => !exclude || !table.get(pid).args.includes(exclude))
  const roles = pids.map((pid) => ({ role: processRole(table.get(pid).args), rssKb: table.get(pid).rssKb }))
  let rssKb = 0
  let pssKb = 0
  let anonKb = 0
  let linux = process.platform === "linux"
  for (const pid of pids) {
    rssKb += table.get(pid).rssKb
    if (linux) {
      const pss = procField(readProc(pid, "smaps_rollup") || "", "Pss")
      const anon = procField(readProc(pid, "status") || "", "RssAnon")
      if (pss === null || anon === null) linux = false
      else { pssKb += pss; anonKb += anon }
    }
  }
  return { processes: pids.length, rssKb, pssKb: linux ? pssKb : null, anonKb: linux ? anonKb : null, roles }
}

/** Samples a tree's memory every `intervalMs` and keeps the peak. */
function startSampler(root, exclude, intervalMs = 100) {
  const state = { peakRssKb: 0, peakPssKb: null, peakProcesses: 0, last: null, samples: 0 }
  const tick = () => {
    const memory = treeMemory(root, exclude)
    if (memory.processes === 0) return
    state.last = memory
    state.samples += 1
    if (memory.rssKb > state.peakRssKb) state.peakRoles = memory.roles
    state.peakRssKb = Math.max(state.peakRssKb, memory.rssKb)
    state.peakProcesses = Math.max(state.peakProcesses, memory.processes)
    if (memory.pssKb !== null) state.peakPssKb = Math.max(state.peakPssKb ?? 0, memory.pssKb)
  }
  tick()
  const timer = setInterval(tick, intervalMs)
  return { state, stop: () => { clearInterval(timer); tick(); return state } }
}

function benchEnv(extra) {
  const nodeOptions = [process.env.NODE_OPTIONS, `--require ${JSON.stringify(PRELOAD)}`].filter(Boolean).join(" ")
  return { ...process.env, NODE_OPTIONS: nodeOptions, ...extra }
}

function dirStats(root) {
  let bytes = 0
  let files = 0
  let packages = 0
  const walk = (dir) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name)
      if (entry.isSymbolicLink()) continue
      if (entry.isDirectory()) {
        const parent = path.basename(dir)
        const inModules = parent === "node_modules" || (parent.startsWith("@") && path.basename(path.dirname(dir)) === "node_modules")
        if (inModules && !entry.name.startsWith(".") && !entry.name.startsWith("@") && fs.existsSync(path.join(full, "package.json"))) packages += 1
        walk(full)
      } else if (entry.isFile()) {
        files += 1
        bytes += fs.statSync(full).size
      }
    }
  }
  walk(root)
  return { bytes, files, packages }
}

function hostInfo(options) {
  const cpus = os.cpus()
  return {
    platform: process.platform,
    arch: process.arch,
    node: process.versions.node,
    cpus: cpus.length,
    cpuModel: cpus[0]?.model?.trim() || null,
    totalMemBytes: os.totalmem(),
    memoryCapMiB: options.memoryCapMib ? Number(options.memoryCapMib) : null,
  }
}

// Optional packages are product SDKs (Teams, Azure, Stripe, mail) that a small host leaves out; every
// stage below must run without them.
const EDGE_INSTALL_OMIT = ["--omit=dev", "--omit=optional"]

function install(tarball, workDir) {
  const prefix = path.join(workDir, "install")
  fs.mkdirSync(prefix, { recursive: true })
  const started = Date.now()
  const result = spawnSync("npm", ["install", path.resolve(tarball), ...EDGE_INSTALL_OMIT, "--ignore-scripts", "--no-audit", "--no-fund", "--prefix", prefix], { encoding: "utf8" })
  if (result.status !== 0) throw new Error(`npm install failed: ${result.stderr || result.stdout}`)
  const root = path.join(prefix, "node_modules", "@ouro.bot", "cli")
  return { root, install: { ms: Date.now() - started, tarballBytes: fs.statSync(tarball).size, omit: EDGE_INSTALL_OMIT.join(" "), ...dirStats(prefix) } }
}

function cliOnce(root, workDir, run) {
  const home = path.join(workDir, "cli-home")
  fs.mkdirSync(home, { recursive: true })
  const out = path.join(workDir, `cli-${run}.jsonl`)
  const started = process.hrtime.bigint()
  const result = spawnSync(process.execPath, [path.join(root, "dist", "heart", "daemon", "ouro-entry.js"), "--version"], {
    cwd: home,
    env: benchEnv({ HOME: home, EDGE_BENCH_OUT: out }),
    encoding: "utf8",
  })
  const elapsed = Number(process.hrtime.bigint() - started) / 1e6
  if (result.status !== 0) throw new Error(`ouro --version exited ${result.status}: ${result.stderr}`)
  return { ms: Math.round(elapsed), snapshot: latestSnapshots(fs.readFileSync(out, "utf8").split("\n"), "exit")[0] || null }
}

/** `ouro --version` `runs` times for each package root, taking turns between them; one result per root. */
async function measureCli(roots, workDirs, runs) {
  const wall = roots.map(() => [])
  const snapshots = roots.map(() => null)
  for (let run = 0; run < runs; run += 1) {
    for (const side of interleaveOrder(run, roots.length)) {
      const { ms, snapshot } = cliOnce(roots[side], workDirs[side], run)
      wall[side].push(ms)
      snapshots[side] = snapshot || snapshots[side]
    }
  }
  return roots.map((_, side) => ({
    wallMs: median(wall[side]),
    wallMsRuns: wall[side],
    maxRssKb: snapshots[side]?.maxRssKb ?? null,
    modules: snapshots[side]?.modules ?? null,
    topPackages: topPackages(snapshots[side]?.byPackage),
  }))
}

async function stopTree(pid, timeoutMs = 10_000) {
  try { process.kill(pid, "SIGTERM") } catch { return }
  const gone = await waitFor(() => { try { process.kill(pid, 0); return false } catch { return true } }, timeoutMs, 100)
  if (gone === null) { try { process.kill(pid, "SIGKILL") } catch { /* already gone */ } }
}

/** Extra time-to-socket takes: a single take flips the ratchet on runner noise (251 ms against 200 ms on a change that never ran the daemon). */
const EXTRA_SOCKET_TAKES = 2

async function takeTimeToSocket(root, workDir, index) {
  const home = path.join(workDir, `daemon-take-${index}`)
  fs.mkdirSync(home, { recursive: true })
  const socket = unixSocketPath(home)
  const child = spawn(process.execPath, [path.join(root, "dist", "heart", "daemon", "daemon-entry.js"), "--socket", socket], {
    cwd: home,
    env: benchEnv({ HOME: home }),
    stdio: "ignore",
  })
  try {
    const ms = await waitFor(() => fs.existsSync(socket), 120_000, SOCKET_POLL_MS)
    if (ms === null) throw new Error("daemon never opened its socket")
    return ms
  } finally {
    await stopTree(child.pid)
  }
}

async function measureIdleDaemon(root, parentDir, idleSeconds, index) {
  // A directory per reading, so a later one never sees an earlier one's socket or snapshot file.
  const workDir = path.join(parentDir, `d${index}`)
  const home = path.join(workDir, "daemon-home")
  fs.mkdirSync(home, { recursive: true })
  const socket = unixSocketPath(workDir)
  const out = path.join(workDir, "daemon.jsonl")
  const started = Date.now()
  const child = spawn(process.execPath, [path.join(root, "dist", "heart", "daemon", "daemon-entry.js"), "--socket", socket], {
    cwd: home,
    env: benchEnv({ HOME: home, EDGE_BENCH_OUT: out, EDGE_BENCH_SNAP_AT: String(idleSeconds) }),
    stdio: "ignore",
  })
  let first
  try {
    const firstMs = await waitFor(() => fs.existsSync(socket), 120_000, SOCKET_POLL_MS)
    if (firstMs === null) throw new Error("daemon never opened its socket")
    await sleep(Math.max(0, idleSeconds * 1000 - (Date.now() - started)) + 500)
    const memory = treeMemory(child.pid)
    const snapshot = latestSnapshots(fs.readFileSync(out, "utf8").split("\n")).find((record) => record.pid === child.pid)
    first = { firstMs, memory, snapshot }
  } finally {
    await stopTree(child.pid)
  }
  return first
}

/**
 * Extra idle readings: one reading flipped the ratchet twice with no change to what the daemon loads (+11% RSS, +17% PSS
 * on a lock-file-only PR and on a prompt-text PR). The lowest counts, since two of three have read 9% too high as well
 * (77480, 78332 and 70960 kB beside a base of about 71000, on 2026-12-28).
 */
const EXTRA_IDLE_TAKES = 2

async function idleReadings(count, take) {
  const idles = Array.from({ length: count }, () => [])
  for (let i = 0; i <= EXTRA_IDLE_TAKES; i += 1) {
    for (const side of interleaveOrder(i, count)) idles[side].push(await take(side, i))
  }
  return idles
}

/**
 * The idle figures from one build's readings. A process that had exited would make its reading the lowest, and one that
 * is only sometimes there would be left out, so either one fails the run.
 */
function idleMemory(name, readings, platform) {
  const linux = platform === "linux"
  const idleTakes = readings.map(({ processes, rssKb, pssKb, anonKb }, i) => {
    if (!processes || !Number.isFinite(rssKb) || (linux && !Number.isFinite(pssKb))) {
      throw new Error(`incomplete idle memory for ${name}, reading ${i + 1}`)
    }
    return { processes, rssKb, pssKb, anonKb }
  })
  const counts = idleTakes.map((take) => take.processes)
  if (new Set(counts).size > 1) throw new Error(`the idle readings of ${name} found different numbers of processes: ${counts.join(", ")}`)
  return {
    idleTakes,
    processes: counts[0],
    idleRssKb: lowest(idleTakes.map((take) => take.rssKb)),
    idlePssKb: lowest(idleTakes.map((take) => take.pssKb)),
    idleAnonKb: lowest(idleTakes.map((take) => take.anonKb)),
  }
}

/** An agentless daemon per package root: idle memory as the lowest of several readings, time to socket in takes that alternate between the roots. */
async function measureDaemon(roots, workDirs, idleSeconds, takeIdle = measureIdleDaemon, takeSocket = takeTimeToSocket) {
  const idles = await idleReadings(roots.length, (side, i) => takeIdle(roots[side], workDirs[side], idleSeconds, i))
  // The extra takes start only after every idle daemon is gone, so they never compete with one.
  const takes = idles.map((readings) => [readings[0].firstMs])
  for (let i = 1; i <= EXTRA_SOCKET_TAKES; i += 1) {
    for (const side of interleaveOrder(i, roots.length)) takes[side].push(await takeSocket(roots[side], workDirs[side], i))
  }
  const parts = idles.map((readings, side) => {
    const first = readings[0]
    const name = side < roots.length - 1 ? "baseline daemon" : "current daemon"
    return {
      readyMs: median(takes[side]),
      takes: takes[side],
      ...idleMemory(name, readings.map((reading) => reading.memory), process.platform),
      modules: first.snapshot?.modules ?? null,
      topPackages: topPackages(first.snapshot?.byPackage),
    }
  })
  // CI keeps only the change's file.
  if (parts.length === 2) parts[1].baselineIdleTakes = parts[0].idleTakes
  return parts
}

function writeExecutable(file, body) {
  fs.writeFileSync(file, body, { mode: 0o755 })
}

// A vault CLI and OS unlock stores that answer from JSON files, so the stack
// runs with no network and no real secrets. Same contract as the hermetic
// integration lane's fakes.
function writeFakes(binDir, statePath, unlockPath) {
  const reader = `const fs = require("fs")\nconst read = (p) => JSON.parse(fs.readFileSync(p, "utf8"))\nconst write = (p, v) => fs.writeFileSync(p, JSON.stringify(v))\nconst args = process.argv.slice(2)\n`
  writeExecutable(path.join(binDir, "bw"), `#!/usr/bin/env node
${reader}const statePath = ${JSON.stringify(statePath)}
fs.appendFileSync(statePath + ".calls", (args[0] || "") + "\\n")
const state = read(statePath)
const password = () => { const i = args.indexOf("--passwordenv"); return i >= 0 ? process.env[args[i + 1]] : args[args[0] === "login" ? 2 : 1] }
const out = (v) => { process.stdout.write(typeof v === "string" ? v : JSON.stringify(v)); process.exit(0) }
if (args[0] === "status") out({ status: state.status, serverUrl: state.serverUrl || undefined, userEmail: state.status === "unlocked" ? state.email : undefined })
if (args[0] === "config" && args[1] === "server") { state.serverUrl = args[2]; write(statePath, state); out("") }
if (args[0] === "login" || args[0] === "unlock") {
  if (password() !== state.secret) { process.stderr.write("invalid master password\\n"); process.exit(1) }
  state.status = "unlocked"; write(statePath, state); out(state.session + "\\n")
}
if (args[0] === "sync") out("")
if (args[0] === "list" && args[1] === "items") { const i = args.indexOf("--search"); out(i < 0 ? state.items : state.items.filter((item) => item.name === args[i + 1] || (item.login.uris || []).some((u) => String(u.uri).includes(args[i + 1])))) }
if (args[0] === "get" && args[1] === "item") { const item = state.items.find((e) => e.id === args[2] || e.name === args[2]); if (!item) { process.stderr.write("item not found\\n"); process.exit(1) } out(item) }
if ((args[0] === "create" || args[0] === "edit") && args[1] === "item") {
  const payload = JSON.parse(Buffer.from(fs.readFileSync(0, "utf8").trim(), "base64").toString("utf8"))
  const index = args[0] === "edit" ? state.items.findIndex((e) => e.id === args[2]) : -1
  const item = { ...(index >= 0 ? state.items[index] : {}), ...payload, id: index >= 0 ? state.items[index].id : "item-" + (state.items.length + 1), revisionDate: new Date().toISOString() }
  if (index >= 0) state.items[index] = item; else state.items.push(item)
  write(statePath, state); out({ id: item.id })
}
if (args[0] === "delete" && args[1] === "item") { state.items = state.items.filter((e) => e.id !== args[2]); write(statePath, state); out("") }
process.stderr.write("unexpected fake bw args: " + JSON.stringify(args) + "\\n"); process.exit(1)
`)
  const unlock = (name, lookup, store) => writeExecutable(path.join(binDir, name), `#!/usr/bin/env node
${reader}const unlockPath = ${JSON.stringify(unlockPath)}
const after = (flag) => args[args.indexOf(flag) + 1]
${lookup}
${store}
process.stderr.write("unexpected fake ${name} args: " + JSON.stringify(args) + "\\n"); process.exit(1)
`)
  unlock("security",
    `if (args[0] === "find-generic-password") { const v = read(unlockPath)[after("-s") + ":" + after("-a")]; if (!v) process.exit(44); process.stdout.write(v + "\\n"); process.exit(0) }`,
    `if (args[0] === "add-generic-password") { const s = read(unlockPath); s[after("-s") + ":" + after("-a")] = after("-w"); write(unlockPath, s); process.exit(0) }`)
  unlock("secret-tool",
    `if (args[0] === "--version") { process.stdout.write("fake-secret-tool 1.0\\n"); process.exit(0) }\nif (args[0] === "lookup") { const v = read(unlockPath)[after("service") + ":" + after("account")]; if (!v) process.exit(1); process.stdout.write(v + "\\n"); process.exit(0) }`,
    `if (args[0] === "store") { const s = read(unlockPath); s[after("service") + ":" + after("account")] = fs.readFileSync(0, "utf8").trim(); write(unlockPath, s); process.exit(0) }`)
}

/**
 * A Bitwarden-compatible vault server (prelogin, password login, sync) holding the given items
 * encrypted the way Vaultwarden stores them, so the stack reads its vault natively, as it does
 * in production, with the real KDF cost (PBKDF2-SHA256, 600,000 iterations).
 */
async function startFakeVault(email, secret) {
  const crypto = require("crypto")
  const iterations = 600_000
  const masterKey = crypto.pbkdf2Sync(secret, email.toLowerCase(), iterations, 32, "sha256")
  const hash = crypto.pbkdf2Sync(masterKey, secret, 1, 32, "sha256").toString("base64")
  const expand = (info) => crypto.createHmac("sha256", masterKey).update(Buffer.concat([Buffer.from(info), Buffer.from([1])])).digest()
  const stretched = Buffer.concat([expand("enc"), expand("mac")])
  const userKey = crypto.randomBytes(64)
  // A JWT naming the account, as Bitwarden and Vaultwarden issue.
  const jwtPart = (value) => Buffer.from(JSON.stringify(value)).toString("base64url")
  const accessToken = `${jwtPart({ alg: "none" })}.${jwtPart({ sub: "edge-benchmark-user", email })}.edge-benchmark`
  const encrypt = (data, key) => {
    const iv = crypto.randomBytes(16)
    const cipher = crypto.createCipheriv("aes-256-cbc", key.subarray(0, 32), iv)
    const ct = Buffer.concat([cipher.update(data), cipher.final()])
    const mac = crypto.createHmac("sha256", key.subarray(32)).update(iv).update(ct).digest()
    return `2.${iv.toString("base64")}|${ct.toString("base64")}|${mac.toString("base64")}`
  }
  const text = (value) => (typeof value === "string" ? encrypt(Buffer.from(value, "utf8"), userKey) : null)
  let ciphers = []
  const setItems = (items) => { ciphers = items.map((item) => ({
    id: item.id,
    type: 1,
    name: text(item.name),
    notes: text(item.notes),
    revisionDate: item.revisionDate,
    login: { username: text(item.login.username), password: text(item.login.password), uris: (item.login.uris || []).map((u) => ({ uri: text(u.uri) })) },
  })) }
  const requests = []
  const server = http.createServer((req, res) => {
    let body = ""
    req.setEncoding("utf8")
    req.on("data", (chunk) => { body += chunk })
    req.on("end", () => {
      requests.push(String(req.url).split("?")[0])
      const send = (status, value) => { res.writeHead(status, { "content-type": "application/json" }); res.end(JSON.stringify(value)) }
      if (req.url === "/identity/accounts/prelogin") return send(200, { kdf: 0, kdfIterations: iterations })
      if (req.url === "/identity/connect/token") {
        const form = new URLSearchParams(body)
        if (form.get("username") !== email || form.get("password") !== hash) return send(400, { error: "invalid_grant", ErrorModel: { Message: "Username or password is incorrect. Try again" } })
        return send(200, { access_token: accessToken, expires_in: 3600, Key: encrypt(userKey, stretched) })
      }
      if (String(req.url).startsWith("/api/sync")) {
        if (req.headers.authorization !== `Bearer ${accessToken}`) return send(401, {})
        return send(200, { ciphers })
      }
      send(404, {})
    })
  })
  await new Promise((resolve, reject) => { server.once("error", reject); server.listen(0, "127.0.0.1", resolve) })
  return { server, requests, setItems, url: `http://127.0.0.1:${server.address().port}` }
}

/** An OpenAI-compatible model that answers every request at once and logs when each arrived. */
async function startFakeModel() {
  const requests = []
  const server = http.createServer((req, res) => {
    let body = ""
    req.setEncoding("utf8")
    req.on("data", (chunk) => { body += chunk })
    req.on("end", () => {
      requests.push({ at: Date.now(), url: req.url, bytes: body.length })
      if (req.method !== "POST" || !String(req.url).endsWith("/chat/completions")) {
        res.writeHead(404, { "content-type": "application/json" })
        res.end(JSON.stringify({ error: { message: "not found" } }))
        return
      }
      if (JSON.parse(body).stream) {
        const chunk = (choice) => `data: ${JSON.stringify({ id: "chatcmpl-edge", object: "chat.completion.chunk", created: 1, model: MODEL, choices: [{ index: 0, ...choice }] })}\n\n`
        res.writeHead(200, { "content-type": "text/event-stream" })
        res.end(`${chunk({ delta: { role: "assistant", content: "pong" }, finish_reason: null })}${chunk({ delta: {}, finish_reason: "stop" })}data: [DONE]\n\n`)
        return
      }
      res.writeHead(200, { "content-type": "application/json" })
      res.end(JSON.stringify({
        id: "chatcmpl-edge",
        object: "chat.completion",
        created: 1,
        model: MODEL,
        choices: [{ index: 0, message: { role: "assistant", content: "pong" }, finish_reason: "stop" }],
        usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 },
      }))
    })
  })
  await new Promise((resolve, reject) => { server.once("error", reject); server.listen(0, "127.0.0.1", resolve) })
  return { server, requests, baseUrl: `http://127.0.0.1:${server.address().port}` }
}

function seedAgent(home, baseUrl, vaultUrl) {
  const bundlesRoot = path.join(home, "AgentBundles")
  const agentRoot = path.join(bundlesRoot, `${AGENT}.ouro`)
  for (const dir of ["state", "friends", "inbox", "tasks", "desk/_record/diary/daily", "desk/_record/notes"]) {
    fs.mkdirSync(path.join(agentRoot, dir), { recursive: true })
  }
  fs.writeFileSync(path.join(agentRoot, "agent.json"), `${JSON.stringify({
    version: 2,
    enabled: true,
    humanFacing: { provider: "github-copilot", model: MODEL },
    agentFacing: { provider: "github-copilot", model: MODEL },
    senses: { cli: { enabled: false }, teams: { enabled: false }, bluebubbles: { enabled: false } },
    sync: { enabled: false },
    phrases: { thinking: ["working"], tool: ["running tool"], followup: ["processing"] },
    vault: { email: VAULT_EMAIL, serverUrl: vaultUrl },
  }, null, 2)}\n`)
  const updatedAt = new Date().toISOString()
  const credential = JSON.stringify({
    schemaVersion: 1,
    kind: "provider-credential",
    provider: "github-copilot",
    updatedAt,
    credentials: { githubToken: "edge-benchmark-token" },
    config: { baseUrl },
    provenance: { source: "manual", updatedAt },
  })
  return {
    bundlesRoot,
    vaultState: {
      status: "unauthenticated",
      serverUrl: "",
      email: VAULT_EMAIL,
      secret: VAULT_SECRET,
      session: "edge-benchmark-session",
      items: [{
        id: "provider-github-copilot",
        name: "providers/github-copilot",
        login: { username: "github-copilot", password: credential, uris: [{ uri: "https://providers/github-copilot" }] },
        notes: "edge benchmark provider credential",
        revisionDate: updatedAt,
      }],
    },
  }
}

async function measureStack(root, stackDir, options, withTurn) {
  const home = path.join(stackDir, "home")
  const binDir = path.join(stackDir, "bin")
  fs.mkdirSync(binDir, { recursive: true })
  const model = await startFakeModel()
  const vault = await startFakeVault(VAULT_EMAIL, VAULT_SECRET)
  const vaultUrl = vault.url
  const { bundlesRoot, vaultState } = seedAgent(home, model.baseUrl, vaultUrl)
  vault.setItems(vaultState.items)
  const statePath = path.join(stackDir, "vault.json")
  const unlockPath = path.join(stackDir, "unlock.json")
  fs.writeFileSync(statePath, JSON.stringify(vaultState))
  fs.writeFileSync(unlockPath, JSON.stringify({ [`ouro.vault:${vaultUrl}:${VAULT_EMAIL}`]: VAULT_SECRET }))
  writeFakes(binDir, statePath, unlockPath)
  const vaultCalls = () => {
    try { return fs.readFileSync(`${statePath}.calls`, "utf8").split("\n").filter(Boolean).length } catch { return 0 }
  }

  const socket = unixSocketPath(stackDir)
  const pidFile = path.join(stackDir, "daemon.pid")
  const out = path.join(stackDir, "stack.jsonl")
  const env = benchEnv({
    HOME: home,
    PATH: `${binDir}${path.delimiter}${process.env.PATH}`,
    OURO_BW_BINARY: path.join(binDir, "bw"),
    EDGE_BENCH_OUT: out,
    EDGE_BENCH_SNAP_AT: String(options.idleSeconds),
  })
  // Async on purpose: the fake model answers from this process's event loop.
  const cli = (args) => new Promise((resolve) => {
    const started = Date.now()
    const child = spawn(process.execPath, [CLI_RUNNER, root, socket, bundlesRoot, home, pidFile, JSON.stringify(args)], { cwd: home, env, stdio: ["ignore", "pipe", "pipe"] })
    let stdout = ""
    let stderr = ""
    child.stdout.on("data", (chunk) => { stdout += chunk })
    child.stderr.on("data", (chunk) => { stderr += chunk })
    const timer = setTimeout(() => child.kill("SIGKILL"), 180_000)
    child.on("close", (status) => { clearTimeout(timer); resolve({ ms: Date.now() - started, status, stdout, stderr }) })
  })

  let daemonPid = null
  try {
    const up = await cli(["up", "--no-repair"])
    if (up.status !== 0) throw new Error(`ouro up exited ${up.status}: ${(up.stdout + up.stderr).slice(-800)}`)
    daemonPid = Number(fs.readFileSync(pidFile, "utf8"))
    const upStarted = Date.now() - up.ms
    await sleep(Math.max(0, options.idleSeconds * 1000 - (Date.now() - upStarted)) + 1000)
    const idle = treeMemory(daemonPid, binDir)
    if (!withTurn) return { idle }

    const snapshots = latestSnapshots(fs.readFileSync(out, "utf8").split("\n"))
    const tree = new Set(treePids(psTable(), daemonPid))
    const inTree = snapshots.filter((record) => tree.has(record.pid) && !FAKES.has(record.role))
    const stack = {
      upMs: up.ms,
      vaultCalls: vaultCalls(),
      vaultLogins: vault.requests.filter((url) => url === "/identity/connect/token").length,
      vaultSyncs: vault.requests.filter((url) => url === "/api/sync").length,
      processes: idle.processes,
      modules: inTree.reduce((sum, record) => sum + record.modules, 0) || null,
      roles: inTree.map((record) => ({ role: record.role, modules: record.modules, rssKb: Math.round(record.rss / 1024), topPackages: topPackages(record.byPackage) })),
    }

    // What each process has loaded once the turn is over, for the report's "heaviest packages".
    const turnModuleRoles = () => {
      const pids = new Set(treePids(psTable(), daemonPid))
      return latestSnapshots(fs.readFileSync(out, "utf8").split("\n"))
        .filter((record) => pids.has(record.pid) && !FAKES.has(record.role))
        .map((record) => ({ role: record.role, modules: record.modules, topPackages: topPackages(record.byPackage) }))
    }

    // Turn: one operator message, measured until the stack is quiet again.
    const before = model.requests.length
    const vaultBefore = vaultCalls()
    const vaultRequestsBefore = vault.requests.length
    const sampler = startSampler(daemonPid, binDir)
    const sent = Date.now()
    const msg = await cli(["msg", "--to", AGENT, "edge benchmark: say pong"])
    if (msg.status !== 0) throw new Error(`ouro msg exited ${msg.status}: ${(msg.stdout + msg.stderr).slice(-800)}`)
    const firstWait = await waitFor(() => model.requests.length > before, options.turnTimeoutMs)
    let settledMs = null
    if (firstWait !== null) {
      await waitFor(() => Date.now() - model.requests[model.requests.length - 1].at >= options.turnQuietMs, options.turnTimeoutMs)
      settledMs = model.requests[model.requests.length - 1].at - sent
    }
    const peak = sampler.stop()
    const turn = {
      firstRequestMs: firstWait === null ? null : model.requests[before].at - sent,
      settledMs,
      modelRequests: model.requests.length - before,
      vaultCalls: vaultCalls() - vaultBefore,
      vaultLogins: vault.requests.slice(vaultRequestsBefore).filter((url) => url === "/identity/connect/token").length,
      vaultSyncs: vault.requests.slice(vaultRequestsBefore).filter((url) => url === "/api/sync").length,
      peakProcesses: peak.peakProcesses,
      peakRssKb: peak.peakRssKb,
      peakPssKb: peak.peakPssKb,
      afterRssKb: peak.last?.rssKb ?? null,
      processes: peak.last?.processes ?? null,
      roles: peak.last?.roles ?? [],
      peakRoles: peak.peakRoles ?? [],
      moduleRoles: turnModuleRoles(),
    }
    return { idle, stack, turn }
  } finally {
    await cli(["stop"])
    if (daemonPid) await stopTree(daemonPid)
    await new Promise((resolve) => model.server.close(resolve))
    await new Promise((resolve) => vault.server.close(resolve))
  }
}

// The extra memory in #2932 was already present in the same process's earlier snapshot.
// Start fresh each time, serially so the stacks don't share pages. Only the first runs a turn.
async function measureStacks(sides, options, take = measureStack) {
  const readings = await idleReadings(sides.length, async (side, i) => {
    const { root, workDir } = sides[side]
    return take(root, path.join(workDir, `s${i}`), options, i === 0)
  })
  const parts = readings.map((takes, side) => {
    const { stack, turn } = takes[0]
    const { name, result } = sides[side]
    return {
      stack: {
        ...stack,
        ...idleMemory(`${name} stack`, takes.map((reading) => reading.idle), result.host.platform),
      },
      turn,
    }
  })
  // Keep one result file per host: readBaseline counts every JSON file as a separate run.
  if (parts.length === 2) parts[1].stack.baselineIdleTakes = parts[0].stack.idleTakes
  return parts
}

async function measureScenarios(sides, options, names) {
  const roots = sides.map((side) => side.root)
  const workDirs = sides.map((side) => side.workDir)

  // A scenario returns one result part per side. If it fails, every side records it: a comparison needs both.
  const scenario = async (name, fn) => {
    const started = Date.now()
    try {
      const parts = await fn()
      sides.forEach((side, index) => Object.assign(side.result, parts[index]))
      process.stderr.write(`edge-benchmark: ${name} done in ${((Date.now() - started) / 1000).toFixed(1)}s\n`)
    } catch (error) {
      for (const side of sides) side.result.errors.push(`${name}: ${error instanceof Error ? error.message : String(error)}`)
      process.stderr.write(`edge-benchmark: ${name} FAILED: ${error instanceof Error ? error.stack : error}\n`)
    }
  }
  if (names.includes("cli")) await scenario("cli", async () => (await measureCli(roots, workDirs, options.runs)).map((cli) => ({ cli })))
  if (names.includes("daemon")) await scenario("daemon", async () => (await measureDaemon(roots, workDirs, options.idleSeconds)).map((daemon) => ({ daemon })))
  if (names.includes("stack")) await scenario("stack", () => measureStacks(sides, options))
}

async function run(options) {
  const sides = runSides(options).map((side) => {
    // No side name in the path: a macOS temp dir leaves little room under the Unix socket path limit.
    const workDir = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), "ouro-edge-"))
    const result = { schemaVersion: 1, at: new Date().toISOString(), host: hostInfo(options), errors: [] }
    let root = side.root ? path.resolve(side.root) : null
    if (side.tarball) {
      const installed = install(side.tarball, workDir)
      root = installed.root
      result.install = installed.install
    }
    const pkg = JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8"))
    result.package = { version: pkg.version, source: side.tarball ? "packed" : "checkout" }
    return { ...side, workDir, root, result }
  })
  await measureScenarios(sides, options, ["cli", "daemon", "stack"])
  const current = sides.at(-1).result
  const confirmation = await confirmTimings(current, sides.length === 2 ? sides[0].result : null, async (names) => {
    process.stderr.write(`edge-benchmark: confirming timing-only regressions in ${names.join(", ")} once\n`)
    const repeats = sides.map((side) => {
      // Keep socket paths as short as the initial measurement's; each scenario gets fresh homes and snapshots.
      const workDir = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), "ouro-edge-"))
      return { ...side, workDir, result: { ...side.result, errors: [] } }
    })
    await measureScenarios(repeats, options, names)
    return repeats.map((side) => side.result)
  })
  if (confirmation) current.timingConfirmation = confirmation

  for (const side of sides) {
    fs.writeFileSync(side.out, `${JSON.stringify(side.result, null, 2)}\n`)
    process.stderr.write(`edge-benchmark: wrote the ${side.name} result to ${side.out} (work dir ${side.workDir})\n`)
  }
  return sides.at(-1).result
}

function report(options) {
  if (!options.current) throw new Error("--current is required")
  const rawCurrent = JSON.parse(fs.readFileSync(options.current, "utf8"))
  const current = { ...rawCurrent, errors: measurementErrors(rawCurrent) }
  const baseline = readBaseline(options.baseline)
  const gated = options.gate === "on"
  let problem = gated && comparisonProblem(current, baseline)
  let violations = gated && !problem ? ratchetViolations(current, baseline) : []
  const confirmation = current.timingConfirmation
  const confirmationProblem = confirmation && timingConfirmationProblem(rawCurrent, confirmation.initialBaseline, confirmation)
  const confirmed = confirmation && !confirmationProblem && sameBaseline(baseline, confirmation.initialBaseline)
  let markdown = (confirmation ? "## Initial measurement\n\n" : "") + renderReport(current, baseline, options.baselineLabel)
  if (confirmation) {
    markdown += "\n## Timing confirmation\n\n"
    if (!confirmationProblem) {
      markdown += `Remeasured ${confirmation.scenarios.join(", ")} once, both builds taking turns. Other scenarios retain their initial readings.\n\n`
    }
    if (confirmation.current && confirmation.baseline) {
      markdown += renderReport(confirmation.current, confirmation.baseline, "the recorded confirmation baseline")
      const initialKeys = new Set(ratchetViolations(rawCurrent, confirmation.initialBaseline).map((row) => row.key))
      const otherViolations = ratchetViolations({ ...confirmation.current, host: current.host }, confirmation.baseline)
        .filter((row) => !initialKeys.has(row.key))
      if (otherViolations.length) {
        markdown += `\nThe following rows rose beyond their allowances on confirmation. Their initial verdicts still decide; the repeat did not decide the result for these rows:\n${otherViolations.map((row) => `- ${row.label}: ${formatValue(row.baseline, row.unit)} → ${formatValue(row.current, row.unit)}`).join("\n")}\n`
      }
    }
    if (confirmationProblem) {
      markdown += `\n**Timing confirmation: incomplete.** ${confirmationProblem}\n`
    } else if (!confirmed) {
      markdown += "\nThis confirmation applies only to its original paired baseline, not this comparison. The initial readings still decide this gate.\n"
    } else {
      const initialKeys = new Set(ratchetViolations(rawCurrent, confirmation.initialBaseline).map((row) => row.key))
      const repeatedViolations = ratchetViolations({ ...confirmation.current, host: current.host }, confirmation.baseline)
        .filter((row) => initialKeys.has(row.key))
      if (gated && !problem) violations = repeatedViolations
      if (!repeatedViolations.length) {
        markdown += "\n**Initial timing regression not repeated.** The initially failing rows are within their unchanged noise allowances; both measurements are retained above.\n"
      }
    }
  }
  if (problem) markdown += `\n**Ratchet: incomplete.** ${problem}\n`
  else if (gated && !(confirmed && !violations.length)) markdown += `\n${renderRatchet(violations, options.accepted)}`
  process.stdout.write(markdown)
  if (options.summary) fs.appendFileSync(options.summary, markdown)
  // A scenario that could not run is a broken benchmark, not a slow harness.
  if (current.errors?.length || problem) process.exitCode = 1
  if (violations.length > 0 && !options.accepted) process.exitCode = 1
}

async function main() {
  const options = parseArgs(process.argv.slice(2))
  if (options.command === "run") await run(options)
  else if (options.command === "report") report(options)
  else throw new Error("usage: edge-benchmark.cjs run (--tarball <tgz> | --root <dir>) --out <json> | report --current <json> [--baseline <json file or directory of them>] [--summary <file>] [--gate on [--accepted <reason>]]")
}

if (require.main === module) {
  main().catch((error) => {
    process.stderr.write(`${error instanceof Error ? error.message : String(error)}\n`)
    process.exit(1)
  })
}

module.exports = { SOCKET_POLL_MS, nothingPacked, parseArgs, interleaveOrder, runSides, measureCli, measureDaemon, measureStacks, idleMemory, confirmTimings, unixSocketPath, lowest, median, medianBaseline, readBaseline, parsePsTable, processRole, treePids, procField, latestSnapshots, topPackages, compare, renderReport, formatValue, metricValue, METRICS, ratchetLimit, ratchetViolations, renderRatchet, report }
