#!/usr/bin/env node

// The gates that read the source in seconds and need nothing installed or built. This is their only list:
// `npm run lint` runs it, which is how CI does, and so does `npm run release:preflight`, which an agent runs
// before a push. A gate added here is met in both places.

const { spawnSync } = require("child_process")
const path = require("path")

const QUICK_GATES = ["limit-origins-gate.cjs", "marked-cuts-gate.cjs", "living-guide-gate.cjs", "harness-words-gate.cjs"]

/** Runs every gate, also after one fails, so that one run names all there is to fix. */
function runQuickGates(gates = QUICK_GATES, folder = __dirname) {
  const messages = []
  const errors = []
  for (const gate of gates) {
    const { status, error, stdout, stderr } = spawnSync(process.execPath, [path.join(folder, gate)], { encoding: "utf8" })
    const said = `${stdout ?? ""}${stderr ?? ""}`.trim()
    if (status === 0) messages.push(said)
    else errors.push(said || `${gate}: didn't finish${error ? ` (${error.message})` : ""}`)
  }
  return { ok: errors.length === 0, messages, errors }
}

if (require.main === module) {
  const { ok, messages, errors } = runQuickGates()
  for (const message of messages) console.log(message)
  for (const error of errors) console.error(error)
  process.exitCode = ok ? 0 : 1
}

module.exports = { QUICK_GATES, runQuickGates }
