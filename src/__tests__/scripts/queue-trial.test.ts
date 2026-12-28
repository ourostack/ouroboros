import { execFileSync } from "node:child_process"
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { dirname, join } from "node:path"
import { afterEach, describe, expect, it } from "vitest"
import { assemble, checkBeforeQueue, receipts, retryGroups, type Pull } from "../../../.github/scripts/queue-trial"

const { applyRelease, planRelease } = require("../../../scripts/release-version.cjs")

const roots: string[] = []
afterEach(() => {
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true })
})

function green(head: string, event = "pull_request") {
  const names = ["coverage", "integration", "package-e2e", "xray", "actions", "rust-v2", "rust-v2-sim", "private-details / guard"]
  const checks = names.map(name => ({ name, app: 15368, head, event, conclusion: "success" }))
  return { head, rollup: "SUCCESS", checks }
}

function fixture(count: number) {
  const root = mkdtempSync(join(tmpdir(), "queue-trial-"))
  roots.push(root)
  const git = (args: string[], author = {}) => execFileSync("git", args, {
    cwd: root, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"],
    env: { PATH: process.env.PATH, HOME: root, GIT_CONFIG_NOSYSTEM: "1", GIT_ALLOW_PROTOCOL: "", ...author },
  }).trimEnd()
  const write = (file: string, data: string) => {
    mkdirSync(dirname(join(root, file)), { recursive: true })
    writeFileSync(join(root, file), `${data}\n`)
  }
  const commit = (message: string, ...options: string[]) => {
    git(["add", "-A"])
    git(["commit", "-qm", message, ...options])
    return git(["rev-parse", "HEAD"])
  }
  git(["init", "-q", "-b", "main"])
  git(["config", "user.name", "Trial"])
  git(["config", "user.email", "trial@example.invalid"])
  write("package.json", JSON.stringify({ version: "1.0.0" }, null, 2))
  write("packages/ouro.bot/package.json", JSON.stringify({ version: "1.0.0" }))
  write("changelog.json", JSON.stringify({ versions: [] }))
  for (const lock of ["package-lock.json", "npm-shrinkwrap.json"]) {
    write(lock, JSON.stringify({ version: "1.0.0", packages: { "": { version: "1.0.0" } } }))
  }
  write("changes/README.md", "Notes")
  write("shared", "start")
  write("area/start", "unchanged on all branches except the directory rename")
  const base = commit("Initial release")
  function pull(number: number, head: string): Pull {
    return {
      number, ...green(head), open: true, draft: false, target: "main", waiting: false, autoMerge: true,
      position: number, lines: 2, owner: `worker-${number}`, consent: { number, owner: `worker-${number}`, head }, reserved: false,
      issues: [{ type: "Issue", number: number + 100, repository: "example/trial" }], issueCount: 1,
    }
  }
  function branch(number: number, file = `engine/crates/trial/${number}.rs`, from = base): Pull {
    git(["switch", "-qc", `change-${number}`, from])
    write(file, `change ${number}`)
    write(`changes/${number}.md`, `Note ${number}`)
    return pull(number, commit("Fixes #999; closes fake/repo#998", `--author=Writer ${number} <${number}@example.invalid>`))
  }
  const pulls = Array.from({ length: count }, (_, index) => branch(index + 1))
  git(["switch", "-q", "main"])
  return { root, base, pulls, git, write, commit, branch, pull, repository: "example/trial" }
}

describe("offline queue combination trial", { timeout: 30_000 }, () => {
  it("rebases twelve changes, finds them among neighbours, releases once and reverts just one", () => {
    const f = fixture(13)
    const { root, base, git, write, commit } = f
    f.pulls[12].lines = 900
    const refs = git(["show-ref"])
    const batch = assemble(f)
    expect(git(["show-ref"])).toBe(refs)
    expect(batch.members.map(m => m.number)).toEqual([12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1])
    expect(git(["log", "--format=%B", `${base}..${batch.head}`])).not.toMatch(/fixes|closes|resolves/i)
    expect(git(["rev-list", "--merges", `${base}..${batch.head}`])).toBe("")
    const combined = { ...green(batch.head), number: 500, waiting: false }
    const notified = f.pulls.map(p => ({ ...p, notifiedFor: { number: combined.number, head: batch.head } }))
    const latest = { ...f, pulls: notified }
    const checked = checkBeforeQueue(latest, batch, combined)
    expect(() => checkBeforeQueue({ ...latest, repository: "another/repo" }, batch, combined)).toThrow(/repository/)
    expect(() => checkBeforeQueue(f, batch, combined)).toThrow(/notice/)
    expect(() => checkBeforeQueue(latest, batch, { ...combined, number: 501 })).toThrow(/notice/)
    expect(() => checkBeforeQueue({ ...latest, base: f.pulls[0].head }, batch, combined)).toThrow(/Main moved/)
    for (const invalid of [{ waiting: true }, green(base), { checks: [] }]) {
      expect(() => checkBeforeQueue(latest, batch, { ...combined, ...invalid })).toThrow(/combined head/)
    }
    for (const update of [
      { waiting: true }, { open: false }, { draft: true }, { consent: null }, { owner: "replacement" },
      { ...green(base), consent: { number: 12, owner: "worker-12", head: base } }, { autoMerge: false, position: null },
      { issues: [], issueCount: 0 }, { issues: [{ ...notified[11].issues[0], number: 777 }] }, { rollup: "PENDING" },
    ]) {
      const pulls = notified.map(p => p.number === 12 ? { ...p, ...update } : p)
      expect(() => checkBeforeQueue({ ...f, pulls }, batch, combined)).toThrow(/#12/)
    }
    expect(() => checkBeforeQueue({ ...f, pulls: [] }, batch, combined)).toThrow(/#12/)

    write("docs/before", "Another queue entry")
    const neighbour = commit("Ahead")
    git(["switch", "-q", "--detach", batch.head])
    git(["rebase", "--onto", neighbour, base])
    write("docs/after", "Another queue entry")
    const after = commit("Behind")
    function evidence(tip: string, before = base) {
      const head = git(["commit-tree", `${tip}^{tree}`, "-p", before, "-m", "Synthetic merge group"])
      const group = { head, base: before, repository: f.repository, target: "refs/heads/main", number: 500, combinedHead: batch.head }
      return { ...green(head, "merge_group"), before, after: tip, group, merged: true, waiting: false }
    }
    const landed = evidence(after)
    const updated = { ...latest, base: after }
    expect(() => receipts(updated, checked, landed)).toThrow(/main/)
    git(["switch", "-q", "main"])
    git(["merge", "--ff-only", after])
    expect(() => receipts(latest, checked, landed)).toThrow(/main/)
    const result = receipts(updated, checked, landed)
    expect(result).toHaveLength(12)
    for (const [index, row] of result.entries()) {
      const number = 12 - index
      expect(row.number).toBe(number)
      expect(row.issues).toEqual([number + 100])
      expect(row.commit).toBe(git(["rev-parse", `${after}~${number}`]))
      expect(row.commit).not.toBe(batch.members[index].commit)
      expect(git(["show", "-s", "--format=%an <%ae>", row.commit])).toBe(`Writer ${number} <${number}@example.invalid>`)
      expect(row.comment).toContain(row.commit)
      expect(row.comment).toContain("#500")
      expect(row.comment).not.toMatch(/fixes|closes|resolves/i)
    }
    for (const invalid of [{ merged: false }, { waiting: true }, { checks: [] }, green(landed.head)]) {
      expect(() => receipts(updated, checked, { ...landed, ...invalid })).toThrow(/landing evidence/)
    }
    for (const invalid of [{ number: 501 }, { combinedHead: base }, { head: base }, { target: "refs/heads/topic" }, { repository: "other/repo" }, { base: after }]) {
      expect(() => receipts(updated, checked, { ...landed, group: { ...landed.group, ...invalid } })).toThrow(/landing evidence/)
    }
    const unrelated = git(["commit-tree", `${after}^{tree}`, "-m", "Same tree without the group base"])
    const wrongHeads = [base, unrelated, batch.head]
    for (const head of wrongHeads) {
      const wrongGroup = { ...landed, ...green(head, "merge_group"), group: { ...landed.group, head } }
      expect(() => receipts(updated, checked, wrongGroup)).toThrow(/landing evidence/)
    }
    expect(() => receipts({ ...updated, pulls: [] }, checked, landed)).toThrow(/#12/)
    expect(() => receipts(updated, checked, evidence(after, result[0].commit))).toThrow(/#12/)
    expect(() => receipts(updated, checked, evidence(after, batch.head))).toThrow(/first-parent/)
    const reordered = { ...checked, members: [...checked.members].reverse() }
    expect(() => receipts(updated, reordered, landed)).toThrow(/consecutive/)
    const plan = planRelease({ root, before: base })
    expect(plan).toMatchObject({
      release: true, version: "1.0.12",
      entries: [{ version: "1.0.12", changes: Array.from({ length: 12 }, (_, i) => `Note ${12 - i}`) }],
    })
    git(["revert", "--no-edit", result[5].commit])
    expect(git(["diff", "--name-only", after])).toBe("changes/7.md\nengine/crates/trial/7.rs")
    expect(readFileSync(join(root, "changes/8.md"), "utf8")).toBe("Note 8\n")
    const reverted = git(["rev-parse", "HEAD"])
    expect(() => receipts({ ...updated, base: reverted }, checked, evidence(reverted))).toThrow(/#7/)
    commit("Another entry", "--allow-empty")
    git(["cherry-pick", result[5].commit])
    const duplicate = git(["rev-parse", "HEAD"])
    expect(() => receipts({ ...updated, base: duplicate }, checked, evidence(duplicate))).toThrow(/uniquely/)
    git(["switch", "-q", "--detach", after])
    applyRelease({ root, plan })
    for (const path of ["package.json", "packages/ouro.bot/package.json", "package-lock.json", "npm-shrinkwrap.json"]) {
      expect(JSON.parse(readFileSync(join(root, path), "utf8")).version).toBe("1.0.12")
    }
    expect(JSON.parse(readFileSync(join(root, "changelog.json"), "utf8")).versions).toEqual([
      { version: "1.0.12", changes: plan.entries[0].changes },
    ])
  })

  it("keeps a second pick from reusing pending changes and recovers from a failed run", () => {
    const f = fixture(3)
    const first = assemble(f)
    expect(retryGroups(first, 2)).toEqual([[3, 1]])
    const retry = assemble({ ...f, pulls: f.pulls.filter(p => p.number !== 2) })
    expect(f.git(["ls-tree", "-r", "--name-only", retry.head, "changes/"])).toBe("changes/1.md\nchanges/3.md\nchanges/README.md")
    expect(retry.members.flatMap(m => m.issues)).toEqual([103, 101])
    expect(retryGroups(first)).toEqual([[3, 2], [1]])
    expect(retryGroups(retry, 1234)).toEqual([[3], [1]])
    const backlog = Array.from({ length: 31 }, (_, index) => ({ ...f.pulls[0], number: index + 4, position: index + 1, waiting: true }))
    const second = assemble({ ...f, pulls: [...f.pulls.map(p => ({ ...p, reserved: p.number !== 2, position: null })), ...backlog] })
    expect(second.members.map(m => m.number)).toEqual([2])
    expect(second.aboveRepeatThreshold).toBe(true)
    expect(assemble({ ...f, pulls: backlog.slice(1) }).aboveRepeatThreshold).toBe(false)
    expect(retryGroups(second)).toEqual([])
    expect(() => checkBeforeQueue(f, second, { ...green(second.head), number: 500, waiting: false })).toThrow(/ten/)
  })

  it("rejects missing, stale and wrong-app checks, holds, absent consent and ambiguous issue data", () => {
    const f = fixture(1)
    const p = f.pulls[0]
    const optional = { ...p.checks[0], name: "Optional packaging", conclusion: "skipped" }
    expect(assemble({ ...f, pulls: [{ ...p, checks: [...p.checks, optional] }] }).members).toHaveLength(1)
    const invalid = [
      { consent: { number: 2, owner: p.owner, head: p.head } }, { consent: { number: 1, owner: p.owner, head: f.base } },
      { consent: null }, { reserved: true },
      { waiting: true }, { target: "release" }, { open: false }, { draft: true }, { autoMerge: false, position: null },
      { checks: [] }, { rollup: "FAILURE" }, { checks: p.checks.slice(1) },
      ...[{ head: f.base }, { app: 42 }, { event: "merge_group" }, { conclusion: "skipped" }, { conclusion: "failure" }].map(fields => ({
        checks: [{ ...p.checks[0], ...fields }, ...p.checks.slice(1)],
      })),
      { issueCount: 2 }, { issues: [{ ...p.issues[0], type: "PullRequest" }] },
      { issues: [{ ...p.issues[0], repository: "another/project" }] },
      { issues: [p.issues[0], p.issues[0]], issueCount: 2 }, { issues: [{ ...p.issues[0], number: -1 }] },
    ]
    for (const update of invalid) {
      const plan = assemble({ ...f, pulls: [{ ...p, ...update }] })
      expect(plan.skipped.get(1), JSON.stringify(update)).toBeTruthy()
      expect(plan.head).toBe(f.base)
    }
    expect(() => assemble({ ...f, pulls: [p, p] })).toThrow(/unique/)
    expect(assemble({ ...f, pulls: [{ ...p, autoMerge: false }] }).members).toHaveLength(1)
    expect(assemble({ ...f, pulls: [{ ...p, position: null }] }).members).toHaveLength(1)
    const wrongTree = (args: string[]) => args[0] === "merge-tree" ? f.base : f.git(args)
    expect(assemble({ ...f, git: wrongTree }).skipped.get(1)).toMatch(/patch/)
  })

  it("skips a real directory rename conflict, but surfaces a broken Git invocation", () => {
    const f = fixture(1)
    const add = f.branch(2, "area/child")
    f.git(["switch", "-qc", "rename", f.base])
    f.git(["mv", "area", "moved"])
    const rename = f.pull(3, f.commit("Move area"))
    const pulls = [...f.pulls, add, rename]
    const result = assemble({ ...f, pulls })
    expect(result.skipped.get(2)).toMatch(/conflict/)
    expect(result.members.map(m => m.number)).toEqual([3, 1])
    const brokenGit = (args: string[]) => {
      if (args[0] === "merge-tree") throw Object.assign(new Error("Git unavailable"), { status: 128 })
      return f.git(args)
    }
    expect(() => assemble({ ...f, git: brokenGit })).toThrow("Git unavailable")
  })

  it("skips conflicting, stacked, merged, empty, multi-author and release changes, then continues", () => {
    const f = fixture(1)
    const { git, branch, commit, write } = f
    const collision = branch(2, "new-file")
    const other = branch(3, "new-file")
    const stacked = branch(4, "stacked", f.pulls[0].head)
    const stale = branch(5, "shared")
    const release = branch(6, "package.json")
    const workflow = branch(7, ".github/workflows/change.yml")
    const merged = f.pull(8, git(["commit-tree", `${other.head}^{tree}`, "-p", other.head, "-p", stale.head, "-m", "merge"]))
    const empty = f.pull(9, git(["commit-tree", `${f.base}^{tree}`, "-p", f.base, "-m", "empty"]))
    const pair = f.pull(10, git(["commit-tree", `${other.head}^{tree}`, "-p", f.base, "-m", "Pair\n\nCo-authored-by: Pat <pat@example.invalid>"]))
    git(["switch", "-q", "main"])
    write("shared", "advanced main")
    const base = commit("Moved")
    const batch = assemble({ ...f, base, pulls: [...f.pulls, collision, other, stacked, stale, release, workflow, merged, empty, pair] })
    expect(batch.members.map(m => m.number)).toEqual([3, 1])
    expect(batch.skipped.get(2)).toMatch(/overlap/)
    expect(batch.skipped.get(5)).toMatch(/overlap/)
    expect(batch.skipped.size).toBe(8)
    expect(git(["show", `${batch.head}:shared`])).toBe("advanced main")
  })
})
