#!/usr/bin/env node

// What the harness leaves out, it says in its place. An agent can't ask for what it doesn't know is
// gone, so every cut a change adds to the crates that make what a model reads says beside it how the
// reader learns of it, or why no model reads it. A change answers only for the cuts it adds to the
// commit it was built on, never for those that were there or that another change brings.

const { execFileSync } = require("child_process")
const fs = require("fs")
const path = require("path")

// `.take()` empties an Option, `.truncate(true)` opens a file, `.drain(..)` takes all there is, and
// `self.take(…)` is a function of our own.
const CUT = /(?<!\bself)\.(?:take|truncate)\((?!\)|true\)|false\))|\.drain\(\.\.(?!\))/g
const SAID = /(?:^|\s)(?:told|unseen): \S+ \S+/
const FAILURE = "how does whoever reads this learn that something is missing?"
const EXAMPLE = "// told: a line in its place says how many aren't shown\n  // unseen: a cache of its own, which no model reads"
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
  const lines = source.split(/\r?\n/)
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
    for (const _ of code.matchAll(CUT)) cuts.push({ file, name: inside, line: i + 1, code: code.trim(), said: SAID.test(commentAt(lines, i)) })
  })
  return cuts
}

/** Names the unmarked cuts in `after` that weren't in `before`. One that was only moved or renamed around was. */
function checkCuts(before, after) {
  const old = before.filter((cut) => !cut.said)
  let added = after.filter((cut) => !cut.said)
  // One that stayed in its function goes first, so that it's the new one that is named.
  for (const same of [(a, b) => a.file === b.file && a.name === b.name, () => true]) {
    added = added.filter((cut) => {
      const at = old.findIndex((was) => was.code === cut.code && same(was, cut))
      if (at >= 0) old.splice(at, 1)
      return at < 0
    })
  }
  return added.map(({ file, name, line }) => `${file}:${line}: ${name}: ${FAILURE}`)
}

const git = (root, ...args) => execFileSync("git", args, { cwd: root, encoding: "utf8", maxBuffer: Infinity, stdio: ["ignore", "pipe", "pipe"] })

/** The commit this change was built on. In the merge queue that is the change ahead, which main doesn't have yet. */
function baseOf(root, env = process.env) {
  if (env.GITHUB_EVENT_NAME === "merge_group") return JSON.parse(fs.readFileSync(env.GITHUB_EVENT_PATH, "utf8")).merge_group.base_sha
  // GitHub's merge ref, whose first parent is the branch the pull request goes into.
  if (env.GITHUB_EVENT_NAME === "pull_request") return git(root, "rev-parse", "HEAD^1").trim()
  return git(root, "merge-base", "origin/main", "HEAD").trim()
}

/** The cuts before and after this change, in the files it touches. */
function readCuts(root, base) {
  const before = []
  const after = []
  const changed = git(root, "diff", "-M", "--name-status", "--diff-filter=ADMR", "-z", base, "--", ...CRATES.map((crate) => `engine/crates/ouro-${crate}/src/*.rs`)).split("\0")
  while (changed[0]) {
    const status = changed.shift()
    const was = changed.shift()
    const file = status.startsWith("R") ? changed.shift() : was
    if (status !== "A") before.push(...findCuts(file, git(root, "show", `${base}:${was}`)))
    if (status !== "D") after.push(...findCuts(file, fs.readFileSync(path.join(root, file), "utf8")))
  }
  return { before, after }
}

function runCli(root = path.resolve(__dirname, ".."), env = process.env) {
  const { before, after } = readCuts(root, baseOf(root, env))
  const errors = checkCuts(before, after)
  if (errors.length === 0) {
    console.log("marked cuts: pass")
    return 0
  }
  for (const error of errors) console.error(error)
  console.error(`marked cuts: fail (${errors.length}). Say in the text that something is left out and why (ouro_core::cut does for a text), then beside the cut, how:\n  ${EXAMPLE}`)
  return 1
}

if (require.main === module) process.exitCode = runCli()

module.exports = { checkCuts, findCuts, runCli }
