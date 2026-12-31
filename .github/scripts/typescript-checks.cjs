#!/usr/bin/env node
// Whether a change can alter what the TypeScript checks find, so most changes to engine/ don't ask for 22 machines.
//
//   changed <base> [<commit>]   says `typescript=true` or `false` for what lies between them
//   leave-out                   deletes from this checkout everything `changed` calls unread
//
// Before a merge, the jobs that skip on `false` run `leave-out` first. So a test that starts to read such a file fails in its own pull request
// instead of passing on a file that a later change may break unseen: add the file to READ below. That can't catch a test which
// skips files it doesn't find, or asks Git for one (`git show HEAD:engine/...`): add those by hand. main's own run has every file. The gates that read all of
// engine/ or changes/ (limits, changelog) run every time, in `static-checks`.
const { execFileSync } = require("node:child_process")
const { readdirSync, rmdirSync, rmSync } = require("node:fs")
const { dirname } = require("node:path")

// Under engine/ and changes/, only these are read. Seen by their access times over a whole run (31 December 2026).
const UNREAD = /^(?:engine|changes)\//
const READ = [
  "changes/README.md",
  "engine/README.md",
  "engine/crates/ouro-cli/src/lib.rs",
  "engine/crates/ouro-core/tests/fixtures/machine.json",
  "engine/crates/ouro-daemon/desk.lock.json",
  "engine/crates/ouro-daemon/src/hands/friction_issue.mjs",
  "engine/crates/ouro-hands/tests/vault_pipe_cases.json",
  "engine/crates/ouro-vault/src/local.rs",
  "engine/crates/ouro-vault/tests/fixtures/",
  "engine/tools/cargo",
]

const git = (...args) => execFileSync("git", args, { encoding: "utf8", maxBuffer: 1 << 28 }).split("\0").filter(Boolean)
// Vitest runs a file with such a name wherever it is.
const TEST = /\.(?:test|spec)\.[cm]?[jt]sx?$/
const unread = (file) => UNREAD.test(file) && !TEST.test(file) && !READ.some((read) => (read.endsWith("/") ? file.startsWith(read) : file === read))

function changed(base, commit = "HEAD") {
  let files
  try {
    // Without --no-renames, a file that moved out of src/ would only show its new name.
    files = git("diff", "--no-renames", "--name-only", "-z", base, commit)
  } catch (error) {
    return { typescript: true, why: `Git couldn't compare ${base} and ${commit}, so everything runs: ${error.message.split("\n")[0]}` }
  }
  const read = files.filter((file) => !unread(file))
  if (read.length > 0) return { typescript: true, why: `${read.length} of ${files.length} changed files are read by a check, such as ${read.slice(0, 3).join(", ")}` }
  return { typescript: false, why: `no TypeScript check reads any of the ${files.length} changed files` }
}

function leaveOut() {
  const files = git("ls-files", "-z").filter(unread)
  for (const file of files) {
    rmSync(file, { force: true })
    // An empty folder that stays could pass for one with something in it.
    for (let folder = dirname(file); folder !== "." && readdirSync(folder).length === 0; folder = dirname(folder)) rmdirSync(folder)
  }
  console.log(`${files.length} files that no TypeScript check reads are gone. If a test misses one, add it to READ in .github/scripts/typescript-checks.cjs.`)
}

if (require.main === module) {
  const [command, base, commit] = process.argv.slice(2)
  if (command === "leave-out") leaveOut()
  else if (command === "changed" && base) {
    const { typescript, why } = changed(base, commit)
    console.error(why)
    console.log(`typescript=${typescript}`)
  } else {
    console.error("usage: typescript-checks.cjs changed <base> [<commit>] | leave-out")
    process.exit(2)
  }
}

module.exports = { READ, changed, unread }
