#!/usr/bin/env node

// What the harness leaves out, it says in its place. An agent can't ask for what it doesn't know is
// gone, so every cut in the crates that make what a model reads says beside it how the reader learns
// of it, or why no model reads it. Cuts from before this rule are listed in docs/unmarked-cuts.json,
// which may only shrink.

const { execFileSync } = require("child_process")
const fs = require("fs")
const path = require("path")

// `.take()` empties an Option, `.truncate(true)` opens a file, `.drain(..)` takes all there is, and
// `self.take(…)` is a function of our own.
const CUT = /(?<!\bself)\.(?:take|truncate)\((?!\)|true\)|false\))|\.drain\(\.\.(?!\))/g
const SAID = /(?:^|\s)(?:told|unseen): \S+ \S+/
const FAILURE = "how does whoever reads this learn that something is missing?"
const EXAMPLE = "// told: a line in its place says how many aren't shown\n  // unseen: a cache of its own, which no model reads"
const LIST = "docs/unmarked-cuts.json"
// The crates whose text reaches a model. The others draw screens, keep keys or start programs.
const CRATES = ["arc", "core", "daemon", "hands", "mcp", "mind", "providers", "sense-host", "sense-sdk"]

/** The comment beside line `i` and the block right above its statement, as one line. */
function commentAt(lines, i) {
  const words = [(lines[i].match(/\/\/\s*(.*)$/) || [])[1]]
  let start = i
  while (start > 0 && !/^\s*\/\//.test(lines[start - 1]) && !/(?:[;{},]|=>|^\s*)\s*$/.test(lines[start - 1].replace(/\/\/.*$/, ""))) start -= 1
  for (let j = start - 1; j >= 0 && /^\s*\/\//.test(lines[j]); j -= 1) words.unshift(lines[j].replace(/^\s*\/\/[/!]?\s*/, ""))
  return words.filter(Boolean).join(" ")
}

/** Each place `source` cuts something short: the function it is in, its line and whether it says how that is told. */
function findCuts(file, source) {
  const lines = source.split("\n")
  const testsAt = (i) => /^#\[cfg\(test\)\]/.test(lines[i]) && /^(?:#\[.*\]\s*)*(?:pub )?mod \w+ \{/.test(lines.slice(i + 1, i + 4).join(""))
  const cuts = []
  let inside = "(no function)"
  let inTests = false
  lines.forEach((line, i) => {
    // Code may follow a module of tests, which ends at the first brace in the first column.
    if (inTests || testsAt(i)) {
      inTests = line !== "}"
      return
    }
    const code = line.replace(/\/\/.*$/, "")
    const opened = code.match(/^\s*(?:pub(?:\([a-z ]+\))? )?(?:const |async |unsafe )*fn (\w+)/)
    if (opened) inside = opened[1]
    for (const _ of code.matchAll(CUT)) cuts.push({ file, name: inside, line: i + 1, said: SAID.test(commentAt(lines, i)) })
  })
  return cuts
}

function count(cuts) {
  const files = {}
  for (const { file, name, said } of cuts) {
    if (said) continue
    files[file] = files[file] || {}
    files[file][name] = (files[file][name] || 0) + 1
  }
  return files
}

/** Names each function whose unmarked cuts aren't those the list from before the rule has for it. */
function checkCuts(cuts, listed) {
  const now = count(cuts)
  const unsaid = cuts.filter((cut) => !cut.said)
  const errors = unsaid
    .filter(({ file, name }) => now[file][name] > ((listed[file] || {})[name] || 0))
    .map(({ file, name, line }) => `${file}:${line}: ${name}: ${FAILURE}`)
  for (const [file, names] of Object.entries(listed)) {
    for (const [name, times] of Object.entries(names)) {
      if (((now[file] || {})[name] || 0) < times) errors.push(`${file}: ${name} is settled; take it off ${LIST} (--write does it)`)
    }
  }
  return { errors, left: unsaid.length }
}

function readCuts(root) {
  const files = execFileSync("git", ["ls-files", ...CRATES.map((crate) => `engine/crates/ouro-${crate}/src/*.rs`)], { cwd: root, encoding: "utf8" })
  return files.split("\n")
    .filter((file) => file && fs.existsSync(path.join(root, file)))
    .flatMap((file) => findCuts(file, fs.readFileSync(path.join(root, file), "utf8")))
}

/** Shortens the list to what is still unmarked. It never adds to it. */
function shrink(cuts, listed) {
  const now = count(cuts)
  const kept = {}
  for (const [file, names] of Object.entries(listed)) {
    for (const [name, times] of Object.entries(names)) {
      const left = Math.min(times, (now[file] || {})[name] || 0)
      if (left > 0) kept[file] = { ...kept[file], [name]: left }
    }
  }
  return kept
}

function runCli(argv = process.argv.slice(2), root = path.resolve(__dirname, "..")) {
  const cuts = readCuts(root)
  const listPath = path.join(root, LIST)
  let listed = JSON.parse(fs.readFileSync(listPath, "utf8"))
  if (argv.includes("--write")) {
    listed = shrink(cuts, listed)
    fs.writeFileSync(listPath, `${JSON.stringify(listed, null, 2)}\n`)
  }
  const { errors, left } = checkCuts(cuts, listed)
  if (errors.length === 0) {
    console.log(`marked cuts: pass (${left} from before the rule don't say how they are told)`)
    return 0
  }
  for (const error of errors) console.error(error)
  console.error(`marked cuts: fail (${errors.length}). Say in the text that something is left out and why (ouro_core::cut does for a text), then beside the cut, how:\n  ${EXAMPLE}`)
  return 1
}

if (require.main === module) process.exitCode = runCli()

module.exports = { checkCuts, count, findCuts, readCuts, runCli, shrink }
