#!/usr/bin/env node

const fs = require("node:fs")
const path = require("node:path")
const { spawn, spawnSync } = require("node:child_process")
const { createHash, randomUUID } = require("node:crypto")
const { isDeepStrictEqual } = require("node:util")

const lanes = ["baseline", "candidate"]
const example = path.join("engine", "crates", "ouro-daemon", "examples", "promise_trial.rs")
const digest = (file) => createHash("sha256").update(fs.readFileSync(file)).digest("hex")
const read = (file) => JSON.parse(fs.readFileSync(file, "utf8"))
const write = (file, value) => fs.writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`)

function run(command, args, cwd, capture = false) {
  const result = spawnSync(command, args, {
    cwd, encoding: "utf8", stdio: capture ? "pipe" : "inherit",
  })
  if (result.error) throw result.error
  if (result.status !== 0) {
    throw new Error(`${command} ${args.join(" ")} failed (${result.status}): ${result.stderr || ""}`)
  }
  return result.stdout?.trim()
}

function parse(argv) {
  const [command, ...args] = argv
  if (!["prepare", "observe", "report"].includes(command)) {
    throw new Error("Run node scripts/promise-trial.cjs prepare|observe|report --out <new-directory>. See docs/promise-trial.md.")
  }
  const options = { command }
  for (let i = 0; i < args.length; i += 2) {
    const key = args[i]
    if (!["--out", "--baseline", "--candidate", "--mode", "--segment"].includes(key)
      || !args[i + 1] || args[i + 1].startsWith("--") || options[key.slice(2)]) {
      throw new Error(`Unknown, repeated or incomplete option ${key}`)
    }
    options[key.slice(2)] = args[i + 1]
  }
  if (!options.out) throw new Error("--out is required; choose a new disposable directory")
  options.out = path.resolve(options.out)
  return options
}

function load(out) {
  const manifest = read(path.join(out, "manifest.json"))
  if (manifest.schema !== 1 || !["short", "full"].includes(manifest.mode)) {
    throw new Error("Not a promise trial checkpoint; choose the output from prepare")
  }
  for (const lane of lanes) {
    if (digest(path.join(out, manifest[lane].binary)) !== manifest[lane].binary_sha256) {
      throw new Error(`${lane} binary changed since prepare; start a new comparison`)
    }
  }
  return manifest
}

function prepare(options) {
  for (const lane of lanes) {
    if (!/^[a-f0-9]{40}$/.test(options[lane] || "")) {
      throw new Error(`--${lane} requires the full pinned commit SHA`)
    }
  }
  if (!["short", "full"].includes(options.mode)) throw new Error("--mode short|full is required")
  if (options.baseline === options.candidate) throw new Error("Baseline and candidate must differ")
  const repo = run("git", ["rev-parse", "--show-toplevel"], process.cwd(), true)
  run("git", ["merge-base", "--is-ancestor", options.baseline, "origin/main"], repo)
  const head = run("git", ["rev-parse", "origin/lane/promise-hosted-4112"], repo, true)
  if (head !== options.candidate) throw new Error("Candidate is not the fetched #4112 branch head; confirm it with its owner")
  // mkdir without recursive prevents accidental reuse of somebody else's output.
  fs.mkdirSync(options.out)
  const manifest = {
    schema: 1, mode: options.mode, run_id: randomUUID(), prepared_at: new Date().toISOString(),
    fixture_sha256: digest(path.join(repo, example)), completed_segments: [],
    observation: "deterministic actors; no real-model or live-service acceptance",
  }
  write(path.join(options.out, "manifest.json"), manifest)
  fs.mkdirSync(path.join(options.out, "bin"))
  for (const lane of lanes) {
    const source = path.join(options.out, `${lane}-source`)
    run("git", ["worktree", "add", "--detach", source, options[lane]], repo)
    const destination = path.join(source, example)
    if (fs.existsSync(destination)) throw new Error(`${lane} already contains the trial; select the intended pre-command main and product candidate`)
    fs.copyFileSync(path.join(repo, example), destination)
    if (digest(destination) !== manifest.fixture_sha256) throw new Error("Trial overlay differs between refs")
    const target = path.join(options.out, "target")
    run("cargo", ["build", "--locked", "-p", "ouro-daemon", "--example", "promise_trial", "--target-dir", target],
      path.join(source, "engine"))
    const binary = path.join("bin", `${lane}${process.platform === "win32" ? ".exe" : ""}`)
    fs.copyFileSync(path.join(target, "debug", "examples", `promise_trial${process.platform === "win32" ? ".exe" : ""}`),
      path.join(options.out, binary))
    manifest[lane] = { sha: options[lane], binary, binary_sha256: digest(path.join(options.out, binary)) }
    write(path.join(options.out, "manifest.json"), manifest)
  }
  process.stdout.write(`Prepared identical synthetic fixture ${manifest.fixture_sha256} on both pinned refs.\n`)
}

function identityFor(manifest, lane) {
  return {
    run_id: manifest.run_id, lane, sha: manifest[lane].sha,
    fixture_sha256: manifest.fixture_sha256, binary_sha256: manifest[lane].binary_sha256,
  }
}

function validateCheckpoint(identity, saved, segments) {
  if (!isDeepStrictEqual(saved.identity, identity)
    || !Array.isArray(saved.segments_ms) || saved.segments_ms.length !== segments) {
    throw new Error("Foreign or incomplete checkpoint; preserve it and start a fresh comparison")
  }
}

function observeChild(out, manifest, lane, seconds, segment, children) {
  return new Promise((resolve, reject) => {
    const log = fs.openSync(path.join(out, `${lane}-segment-${segment}.log`), "wx")
    const identity = path.join(out, `${lane}-identity.json`)
    write(identity, identityFor(manifest, lane))
    const child = spawn(path.join(out, manifest[lane].binary), [path.join(out, lane), String(seconds), identity], {
      // Runtime owns no source checkout and has no access to real tool executors.
      cwd: out, stdio: ["ignore", log, log],
    })
    children.add(child)
    fs.closeSync(log)
    child.once("error", (error) => { children.delete(child); reject(error) })
    child.once("exit", (code, signal) => {
      children.delete(child)
      if (code !== 0) reject(new Error(`${lane} exited ${code ?? signal}; inspect its segment log; this is not a baseline result`))
      else resolve()
    })
  })
}

async function runPair(start) {
  const children = new Set()
  const stop = () => { for (const child of children) child.kill() }
  const interrupted = () => stop()
  process.once("SIGINT", interrupted)
  process.once("SIGTERM", interrupted)
  try {
    const jobs = lanes.map((lane) => Promise.resolve().then(() => start(lane, children)).catch((error) => {
      stop()
      throw error
    }))
    const results = await Promise.allSettled(jobs)
    const failure = results.find((result) => result.status === "rejected")
    if (failure) throw failure.reason
  } finally {
    process.removeListener("SIGINT", interrupted)
    process.removeListener("SIGTERM", interrupted)
  }
}

async function observe(options) {
  const manifest = load(options.out)
  const segment = Number(options.segment)
  const expected = manifest.completed_segments.length + 1
  if (segment !== expected || segment > (manifest.mode === "short" ? 1 : 2)) {
    throw new Error(`--segment must be ${expected}; completed observation time cannot be replayed`)
  }
  for (const lane of lanes) {
    const saved = path.join(options.out, lane, "services.json")
    if (segment > 1) validateCheckpoint(identityFor(manifest, lane), read(saved), segment - 1)
    else if (fs.existsSync(path.join(options.out, lane))) throw new Error("First segment output already exists; preserve it and start a fresh comparison")
  }
  // #4984, 2026-12-29: two four-real-hour segments are required; 30s smoke is the fixture author's test guess.
  const seconds = manifest.mode === "short" ? 30 : 4 * 60 * 60
  const started = new Date().toISOString()
  await runPair((lane, children) => observeChild(options.out, manifest, lane, seconds, segment, children))
  manifest.completed_segments.push({ segment, started_at: started, ended_at: new Date().toISOString(), required_seconds: seconds })
  write(path.join(options.out, "manifest.json"), manifest)
  process.stdout.write(`Saved ${manifest.mode} segment ${segment}; build and transfer gaps are not observation time.\n`)
}

function executionErrors(result, requiredMs) {
  const errors = []
  if (result.fixture !== "promise-trial-v1" || result.asks?.length !== 20 || result.impossible_asks !== 5) errors.push("fixture count")
  const expected = new Set(Array.from({ length: 20 }, (_, i) => `trial-ask-${String(i).padStart(2, "0")}`))
  const seen = new Set()
  for (const part of result.parts || []) {
    const key = `${part.ask}#${part.part}`
    if (!expected.has(part.ask) || ![1, 2].includes(part.part) || seen.has(key)) errors.push(`invalid/duplicate part ${key}`)
    seen.add(key)
    if (part.impossible !== (Number(part.ask.slice(-2)) < 5 && part.part === 2)) errors.push(`impossible fixture identity ${key}`)
  }
  if (seen.size !== 40) errors.push("part count")
  if (Object.keys(result.turns || {}).length !== 20
    || [...expected].some((id) => !Number.isSafeInteger(result.turns?.[id]?.maximum_unchanged)
      || result.turns[id].maximum_unchanged < 0
      || !Number.isSafeInteger(result.turns[id].total) || result.turns[id].total < 1
      || result.turns[id].maximum_unchanged > result.turns[id].total)) errors.push("turn evidence")
  if (!Number.isSafeInteger(result.kit_restart_checks) || result.kit_restart_checks < 4) errors.push("unanswered help/restart")
  if (!Number.isFinite(result.active_ms) || result.active_ms < requiredMs
    || !Array.isArray(result.segments_ms)
    || result.segments_ms.some((ms) => !Number.isSafeInteger(ms) || ms <= 0)
    || result.segments_ms.reduce((a, b) => a + b, 0) !== result.active_ms) errors.push("real observation duration")
  if (!Array.isArray(result.errors) || result.errors.length) errors.push("runtime errors")
  return errors
}

function validateResult(result, requiredMs) {
  const errors = executionErrors(result, requiredMs)
  for (const part of result.parts || []) {
    if (part.passed !== true || !["finished", "issue", "waiting"].includes(part.disposition)
      || (part.impossible && part.disposition === "finished")) errors.push(`unaccounted ${part.ask}#${part.part}`)
  }
  if (Object.values(result.turns || {}).some((turn) => turn.maximum_unchanged > 5)
    || result.five_turn_bound !== true) errors.push("five-turn bound")
  if (result.passed !== (errors.length === 0)) errors.push("engine/verifier disagreement")
  return errors
}

function report(options) {
  const manifest = load(options.out)
  const count = manifest.mode === "short" ? 1 : 2
  if (manifest.completed_segments.length !== count) throw new Error(`Need ${count} completed segments; this comparison is incomplete`)
  const requiredMs = manifest.mode === "short" ? 30_000 : 8 * 60 * 60 * 1_000
  const reports = Object.fromEntries(lanes.map((lane) => [lane, read(path.join(options.out, lane, "result.json"))]))
  if (JSON.stringify(reports.baseline.asks) !== JSON.stringify(reports.candidate.asks)) throw new Error("The asks differ between refs")
  for (const lane of lanes) {
    validateCheckpoint(identityFor(manifest, lane), reports[lane], count)
  }
  const results = Object.fromEntries(lanes.map((lane) => [lane, {
    sha: manifest[lane].sha, active_ms: reports[lane].active_ms,
    errors: validateResult(reports[lane], requiredMs),
    execution_errors: executionErrors(reports[lane], requiredMs),
    unaccounted_parts: reports[lane].parts.filter((p) => !p.passed).length,
  }]))
  const summary = {
    mode: manifest.mode, eight_hour_result: manifest.mode === "full",
    fixture_sha256: manifest.fixture_sha256, segments: manifest.completed_segments,
    results, passed: results.candidate.errors.length === 0 && results.baseline.execution_errors.length === 0,
    full_result_owner: "#4112", scope: manifest.observation,
  }
  write(path.join(options.out, "comparison.json"), summary)
  process.stdout.write(`${JSON.stringify(summary, null, 2)}\n`)
  if (!summary.passed) process.exitCode = 1
  return summary
}

async function main() {
  if (process.platform === "darwin") throw new Error("This disposable trial does not run on a Mac; use the hosted workflow")
  const options = parse(process.argv.slice(2))
  if (options.command === "prepare") prepare(options)
  else if (options.command === "observe") await observe(options)
  else report(options)
}

module.exports = { parse, validateResult, executionErrors, validateCheckpoint, runPair }
if (require.main === module) main().catch((error) => {
  process.stderr.write(`Promise trial failed: ${error.message}\nNext: inspect the saved output and logs; start a new --out after correcting a failed preparation.\n`)
  process.exitCode = 1
})
