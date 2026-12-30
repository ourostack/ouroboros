import * as childProcess from "node:child_process"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"

import { afterEach, describe, expect, it } from "vitest"

const root = path.resolve(__dirname, "../../..")
const env = { ...process.env, GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1" }
const hour = 3600
const tempDirs: string[] = []

afterEach(() => {
  for (const dir of tempDirs.splice(0)) fs.rmSync(dir, { recursive: true, force: true })
})

// A clone whose origin is a local folder, and a `gh` that lists the runs in each state from a file.
function setUp() {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), "prune-run-refs-"))
  tempDirs.push(base)
  const repo = path.join(base, "repo")
  const git = (args: string[], extra: NodeJS.ProcessEnv = {}) =>
    childProcess.execFileSync("git", args, { cwd: repo, env: { ...env, ...extra }, encoding: "utf8" }).trim()
  childProcess.execFileSync("git", ["init", "-q", "--bare", path.join(base, "origin.git")], { env })
  childProcess.execFileSync("git", ["--git-dir", path.join(base, "origin.git"), "config", "uploadpack.allowFilter", "true"], { env })
  childProcess.execFileSync("git", ["init", "-q", "-b", "main", repo], { env })
  git(["config", "user.name", "t"])
  git(["config", "user.email", "t@example.com"])
  git(["remote", "add", "origin", `file://${path.join(base, "origin.git")}`])
  git(["commit", "-q", "--allow-empty", "-m", "first"])
  git(["push", "-q", "origin", "main"])

  // What engine/tools/cargo pushes: a commit of its own on the one the run checks out.
  const leave = (name: string, age: number, ref = `cargo-run.${name}`) => {
    const date = { GIT_AUTHOR_DATE: `@${now() - age} +0000`, GIT_COMMITTER_DATE: `@${now() - age} +0000` }
    const source = git(["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", `Worktree of ${name}`], date)
    const owner = git(["commit-tree", "HEAD^{tree}", "-p", source, "-m", `Owner of ${name}`], date)
    git(["push", "-q", "origin", `${owner}:refs/run/${ref}`])
    return source
  }
  const runs = (status: string, ...titles: string[]) =>
    fs.writeFileSync(path.join(base, status), JSON.stringify({ workflow_runs: titles.map((title) => ({ display_title: title })) }))
  for (const status of ["requested", "waiting", "pending", "queued", "in_progress"]) runs(status)
  fs.mkdirSync(path.join(base, "bin"))
  fs.writeFileSync(path.join(base, "bin/gh"), `#!/bin/bash
status=$(sed -E 's/.*[?&]status=([a-z_]+).*/\\1/' <<< "$*")
[ -s "${base}/$status" ] || { echo "HTTP 502" >&2; exit 1; }
while [ "$1" != --jq ]; do shift; done
jq -r "$2" "${base}/$status"
`, { mode: 0o755 })

  const prune = () =>
    childProcess.spawnSync(path.join(root, "scripts/prune-run-refs.sh"), {
      cwd: repo,
      encoding: "utf8",
      env: { ...env, PATH: `${base}/bin:${process.env.PATH}`, GITHUB_REPOSITORY: "acme/widgets" },
    })
  const left = () => git(["ls-remote", "origin", "refs/run/*"]).split("\n").filter(Boolean).map((line) => line.split("refs/run/")[1].replace("cargo-run.", ""))
  return { base, leave, runs, prune, left }
}

const now = () => Math.floor(Date.now() / 1000)

describe("scripts/prune-run-refs.sh", { timeout: 60_000 }, () => {
  it("deletes what a dead launcher left, and nothing a run still needs or may be about to", () => {
    const { leave, runs, prune, left } = setUp()
    leave("dead", 2 * hour)
    leave("older launcher's", 100 * hour, "1798420156-4408")
    leave("somebody's own", 100 * hour, "try-4701")
    leave("starting", 60)
    runs("queued", `cargo @${leave("queued", 20 * hour)} test -p a`)
    runs("in_progress", `cargo @${leave("working", 2 * hour)} test ${"x".repeat(456)}...`, `cargo @${"0".repeat(40)} test`)
    const run = prune()
    expect(run.stderr).toBe("")
    expect(run.stdout).toBe("Deleted 2, kept 3. Left 1 that the launcher didn't name.\n")
    expect(run.status).toBe(0)
    expect(left()).toEqual(["queued", "starting", "working", "try-4701"])
  })

  it("deletes nothing when GitHub doesn't list every run that hasn't ended", () => {
    const { base, leave, prune, left } = setUp()
    leave("dead", 2 * hour)
    fs.writeFileSync(path.join(base, "waiting"), "")
    const run = prune()
    expect(run.stderr).toContain("couldn't read the runs that are waiting. Nothing deleted.")
    expect(run.status).toBe(1)
    expect(left()).toEqual(["dead"])
  })

  it("deletes nothing while a run that hasn't ended doesn't name its commit", () => {
    const { leave, runs, prune, left } = setUp()
    leave("whose", 2 * hour)
    runs("queued", "cargo test -p a")
    const run = prune()
    expect(run.stdout).toContain("Nothing deleted")
    expect(run.status).toBe(0)
    expect(left()).toEqual(["whose"])
  })

  it("finds the commit where the workflow puts it in a run's title", () => {
    const workflow = fs.readFileSync(path.join(root, ".github/workflows/cargo-off-host.yml"), "utf8")
    expect(workflow).toMatch(/^run-name: cargo @\$\{\{ inputs\.sha \}\} /m)
  })
})
