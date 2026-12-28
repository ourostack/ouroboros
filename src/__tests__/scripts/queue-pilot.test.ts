import { resolve } from "node:path"
import { describe, expect, it, vi } from "vitest"
import { advancePilot, inspectPilot, type LiveState, type Read } from "../../../.github/scripts/queue-pilot.mts"

const repo = "ourostack/ouroboros"
const sha = (n: number) => n.toString(16).padStart(40, "0")
const targets = [1, 2, 3, 4, 5].map(n => `${n}@${sha(n)}`)
const page = <T>(...nodes: T[]) => ({ totalCount: nodes.length, nodes })

function fixture() {
  const rules = [
    { type: "merge_queue", parameters: { merge_method: "REBASE", grouping_strategy: "ALLGREEN" } },
    { type: "required_status_checks", parameters: { required_status_checks: [
      { context: "linux", integration_id: 12 }, { context: "windows", integration_id: 34 },
    ] } },
  ]
  const pulls = targets.map((_, i) => {
    const number = i + 1
    const head = sha(number)
    const checks = ["linux", "windows", "optional"].map((name, index) => ({
      __typename: "CheckRun", name, databaseId: index + 1, status: "COMPLETED", conclusion: index === 2 ? "SKIPPED" : "SUCCESS",
      checkSuite: { workflowRun: { event: "pull_request" } },
    }))
    const runs = checks.map(c => ({
      name: c.name, id: c.databaseId, app: { id: c.name === "linux" ? 12 : 34 }, head_sha: head,
      status: "completed", conclusion: c.conclusion.toLowerCase(),
    }))
    const commit = { oid: head, authors: { totalCount: 1 }, parents: { totalCount: 1 }, statusCheckRollup: { state: "SUCCESS", contexts: page(...checks) } }
    const pull = {
      number, state: "OPEN", isDraft: false, baseRefName: "main", headRefOid: head, headRepository: { nameWithOwner: repo },
      author: { login: `worker-${number}` }, mergeable: "MERGEABLE", reviewDecision: null as string | null,
      isInMergeQueue: false, mergeQueueEntry: null as { position: number } | null, autoMergeRequest: { enabledAt: "2026-12-28T05:00:00Z" } as object | null,
      files: page({ path: `file-${number}`, changeType: "MODIFIED" }), commits: page({ commit }),
      comments: { totalCount: 0 }, headRefName: `branch-${number}`, labels: page<{ name: string }>(),
      closingIssuesReferences: page({ number: number + 10, state: "OPEN", repository: { nameWithOwner: repo } }),
    }
    const status = `ouro-pr: https://github.com/${repo}/pull/${number} is set to merge once green.`
    return { pull, checks, runs: { total_count: runs.length, check_runs: runs }, status }
  })
  let base = sha(100)
  const calls: string[][] = []
  const read: Read = args => {
    calls.push(args)
    const path = args[1]
    if (path === "graphql") {
      const number = Number(args.find(a => a.startsWith("number="))?.slice(7))
      return JSON.stringify({ data: { repository: { defaultBranchRef: { name: "main", target: { oid: base } }, pullRequest: pulls[number - 1].pull } } })
    }
    if (args[0] === "ouro-pr" && path === "status") return pulls[Number(args[2].split("/").at(-1)) - 1].status
    if (path === `repos/${repo}/rules/branches/main`) return JSON.stringify(args.includes("--slurp") ? [rules] : rules)
    if (path === `repos/${repo}/branches/main`) return JSON.stringify({
      protected: true, commit: { sha: base }, protection: { required_status_checks: { checks: [], contexts: [] } },
    })
    const match = path.match(/\/commits\/([a-f0-9]+)\/check-runs\?/)
    if (match) return JSON.stringify(pulls[parseInt(match[1], 16) - 1].runs)
    throw new Error(`Unexpected operation ${args.join(" ")}`)
  }
  return { pulls, calls, read, rules, advanceMain: () => { base = sha(101) } }
}

describe("live queue pilot inspection", () => {
  it("requires checks from the second rules page as well as the first", () => {
    const f = fixture()
    const report = inspectPilot(targets, args => {
      if (args[1].includes("/rules/") && args.includes("--paginate") && args.includes("--slurp")) {
        return JSON.stringify([f.rules, [{ type: "required_status_checks", parameters: {
          required_status_checks: [{ context: "extra", integration_id: 12 }],
        } }]])
      }
      return f.read(args)
    })
    expect(report.originals.every(p => p.problems.includes("checks missing, stale or not green"))).toBe(true)
    expect(() => inspectPilot(targets, args =>
      args[1].includes("/rules/") ? JSON.stringify([f.rules, null]) : f.read(args))).toThrow(/Incomplete GitHub rules/)
  })

  it("prints a read-only report, reads the canonical status on stderr, and fails visibly on a lost read", async () => {
    const f = fixture()
    const argv = process.argv
    const exitCode = process.exitCode
    const output = vi.spyOn(console, "log").mockImplementation(() => {})
    const errors = vi.spyOn(console, "error").mockImplementation(() => {})
    const run = async (failure?: { error?: Error; status?: number }) => {
      vi.resetModules()
      vi.doMock("node:child_process", () => ({
        spawnSync: (command: string, args: string[]) => {
          expect(command).toBe("gh")
          if (failure) return failure
          const result = f.read(args)
          return { status: 0, stdout: result, stderr: `alias trace\n${result}\n` }
        },
      }))
      process.argv = [argv[0], resolve(__dirname, "../../../.github/scripts/queue-pilot.mts"), ...targets]
      await import("../../../.github/scripts/queue-pilot.mts")
    }
    try {
      await run()
      expect(JSON.parse(output.mock.calls[0][0]).originals[0].problems).toEqual([])
      await run({ status: 3 })
      expect(process.exitCode).toBe(1)
      expect(errors).toHaveBeenLastCalledWith(expect.stringMatching(/exit 3/))
      await run({ error: new Error("missing gh") })
      expect(errors).toHaveBeenLastCalledWith(expect.stringMatching(/missing gh/))
      expect(output).toHaveBeenCalledTimes(1)
    } finally {
      process.argv = argv
      process.exitCode = exitCode
      output.mockRestore()
      errors.mockRestore()
      vi.doUnmock("node:child_process")
      vi.resetModules()
    }
  })

  it("reads five exact heads, but neither auto-merge nor passing checks authorizes a group", () => {
    const f = fixture()
    const result = inspectPilot(targets, f.read)
    expect(result.mode).toBe("read-only")
    expect(result.base).toBe(sha(100))
    expect(result.originals.map(o => o.problems)).toEqual([[], [], [], [], []])
    expect(result.originals[0]).toMatchObject({ number: 1, head: sha(1), issues: [11], position: null })
    expect(result.blockers.join(" ")).toMatch(/agreement/)
    expect(result.blockers.join(" ")).toMatch(/atomic/)
    for (const args of f.calls) {
      expect(args[0] === "ouro-pr" ? args[1] === "status" : args[0] === "api").toBe(true)
      expect(args.join(" ")).not.toMatch(/mutation|--method|--input|\b(?:POST|PATCH|DELETE)\b/)
    }
  })

  function pilot() {
    const f = fixture()
    const selected = inspectPilot(targets, f.read)
    const observed = structuredClone(selected)
    const members = selected.originals.map(({ number, head, author, issues }) => ({ number, head, author, issues }))
    const head = sha(200)
    const owners = members.map(m => ({ number: m.number, head: m.head, worker: `independent-owner-${m.number}` }))
    const prepared = { repository: repo, base: selected.base, number: 200, head, members: structuredClone(members) }
    const notices = members.map(m => `${repo}:200@${head}:${m.number}@${m.head}:notice`)
    const state: LiveState = {
      current: observed, owners, prepared,
      approved: owners.map(o => ({ ...o, active: true, selection: selected.selection })),
      delivery: Object.fromEntries(notices.map(key => [key, "present"])),
      combined: {
        number: 200, head, base: selected.base, members, waiting: false, phase: "held", closingReferences: [],
        checks: { head, rollup: { state: "SUCCESS", contexts: page(...f.pulls[0].checks) }, runs: {
          total_count: 3, check_runs: f.pulls[0].runs.check_runs.map(c => ({ ...c, head_sha: head })),
        } },
      }, completed: [],
    }
    const run = () => advancePilot(selected, { transaction: decide => decide(state) })
    const group = {
      head: sha(500), combined: 200, combinedHead: head, base: selected.base, repository: repo, target: "refs/heads/main",
      rollup: { state: "SUCCESS", contexts: page(...f.pulls[0].checks.map(c =>
        ({ ...c, checkSuite: { workflowRun: { event: "merge_group" } } }))) },
      runs: { total_count: 3, check_runs: f.pulls[0].runs.check_runs.map(c => ({ ...c, head_sha: sha(500) })) },
    }
    return { run, state, selected, members, head, group, notices }
  }

  describe("five-entry pilot handoff", () => {
    it("cannot reuse agreement after restarting with a different closing issue on the same head", () => {
      const { state, selected } = pilot()
      const fresh = fixture()
      fresh.pulls[0].pull.closingIssuesReferences.nodes[0].number = 99
      const restarted = inspectPilot(targets, fresh.read)
      expect(restarted.originals[0].head).toBe(selected.originals[0].head)
      state.current = structuredClone(restarted)
      state.prepared = null
      state.combined = null
      const resume = () => advancePilot(restarted, { transaction: decide => decide(state) })
      expect(resume().kind).toBe("blocked")
      expect(restarted.selection).not.toBe(selected.selection)
      for (const approval of state.approved) approval.selection = restarted.selection
      expect(resume().kind).toBe("prepare-held")
    })

    it("requires atomic observation, bound consent, a held candidate and one notice for each exact head", () => {
      const { run, state, selected, head, notices } = pilot()
      expect(advancePilot(selected, null)).toMatchObject({ kind: "blocked", reason: expect.stringMatching(/atomic/) })
      const saved = state.approved[0]
      state.approved[0] = { ...saved, head: sha(300) }
      expect(run().kind).toBe("blocked")
      state.approved[0] = saved
      const worker = saved.worker
      saved.worker = " "
      expect(run().kind).toBe("blocked")
      saved.worker = worker
      const { combined, prepared } = state
      if (!combined || !prepared) throw new Error("missing pilot")
      state.combined = null
      expect(run().kind).toBe("blocked")
      state.prepared = null
      expect(run()).toMatchObject({ kind: "prepare-held", base: selected.base, members: expect.any(Array) })
      state.combined = combined
      state.prepared = prepared
      state.delivery = Object.fromEntries(notices.map(key => [key, "absent"]))
      for (const { number } of selected.originals) {
        const notice = run()
        expect(notice).toMatchObject({ kind: "notice", number, combined: 200, head })
        expect(run()).toEqual(notice)
        if (notice.kind !== "notice") throw new Error("missing notice")
        expect(notice.body).toContain("#200")
        expect(notice.body).toContain("gh ouro-pr wait")
        expect(notice.body).not.toMatch(/closes|fixes|resolves/i)
        expect(notice.key).toBe(notices[number - 1])
        expect(notice.body).toContain(notice.key)
        state.delivery[notice.key] = "present"
      }
      expect(run()).toMatchObject({ kind: "enqueue", head, number: 200 })
      combined.checks.runs.check_runs[0].conclusion = "failure"
      expect(run().kind).toBe("blocked")
    })

    it("rejects owner substitution, revoked or stale selection grants and a different pilot", () => {
      const { run, state } = pilot()
      const original = state.approved[1]
      for (const fields of [{ worker: state.owners[0].worker }, { active: false }, { selection: "stale" }]) {
        state.approved[1] = { ...original, ...fields }
        expect(run().kind).toBe("blocked")
      }
      state.approved[1] = original
      state.owners[1].worker = "replacement"
      expect(run().kind).toBe("blocked")
      state.owners[1].worker = original.worker
      const combined = state.combined!
      combined.phase = "queued"
      combined.number = 777
      combined.head = sha(777)
      combined.members[0].head = sha(300)
      expect(run().kind).toBe("blocked")
    })

    it("does not resend after a lost acknowledgement or accept a notice for another original head", () => {
      const { state, run, selected, notices } = pilot()
      const key = notices[0]
      state.delivery[key] = "absent"
      expect(run()).toMatchObject({ kind: "notice", key })
      const restart = structuredClone(state)
      const resume = () => advancePilot(selected, { transaction: decide => decide(restart) })
      restart.delivery[key] = "unknown"
      expect(resume().kind).toBe("blocked")
      delete restart.delivery[key]
      restart.delivery[key.replace(sha(1), sha(90))] = "present"
      expect(resume().kind).toBe("blocked")
      restart.delivery[key] = "present"
      expect(resume().kind).toBe("enqueue")
    })

    it("withdraws only the combined entry on a last-moment hold, push, early landing, lost notice or lost consent", () => {
      const { state, selected, head, group } = pilot()
      const combined = state.combined!
      combined.phase = "queued"
      expect(advancePilot(selected, { transaction: decide => decide(state) }).kind).toBe("watch")
      state.group = group
      expect(advancePilot(selected, { transaction: decide => decide(state) })).toEqual({ kind: "admit-group", head: group.head })
      for (const withdraw of [
        (s: LiveState) => { s.current.originals[0].problems.push("waiting") },
        (s: LiveState) => { s.current.originals[1].head = sha(999) },
        (s: LiveState) => { s.current.originals[2].problems.push("landed separately") },
        (s: LiveState) => { s.current.originals[3].issues = [999] },
        (s: LiveState) => { s.current.originals[4].position = 2 },
        (s: LiveState) => { s.approved.pop() },
        (s: LiveState) => { s.delivery = {} },
        (s: LiveState) => { s.combined!.waiting = true },
        (s: LiveState) => { s.combined!.closingReferences.push(11) },
        (s: LiveState) => { s.current.required.pop() },
        (s: LiveState) => { s.current.base = sha(201) },
        (s: LiveState) => { s.group!.combinedHead = sha(202) },
        (s: LiveState) => { s.group!.rollup.contexts.nodes[0].checkSuite.workflowRun.event = "pull_request" },
        (s: LiveState) => { s.group!.runs.check_runs[1].conclusion = "failure" },
      ]) {
        const late = structuredClone(state)
        const result = advancePilot(selected, { transaction: decide => {
          withdraw(late)
          return decide(late)
        } })
        expect(result).toMatchObject({ kind: "withdraw-combined", number: 200, head })
      }
      combined.members[1].author = "changed"
      expect(advancePilot(selected, { transaction: decide => decide(state) }).kind).toBe("blocked")
      combined.number = 2
      expect(advancePilot(selected, { transaction: decide => decide(state) }).kind).toBe("blocked")
    })

    it("reconciles only verified rebased commits, never guesses after partial completion, and resumes without duplicates", () => {
      const { run, state, members, group } = pilot()
      const combined = state.combined!
      combined.phase = "merged"
      expect(run().kind).toBe("blocked")
      state.current.base = sha(502)
      state.group = group
      let ancestor = sha(501)
      let tree = sha(999)
      state.landing = {
        main: sha(501), groupHead: group.head,
        git: ([command, arg]) => {
          if (command === "merge-base") return arg === sha(501) ? ancestor : sha(100)
          if (command === "rev-parse" && arg === `${group.head}^{tree}`) return tree
          if (command === "rev-parse" && arg === `${sha(501)}^{tree}`) return sha(999)
          throw new Error(`Unexpected Git operation: ${command} ${arg}`)
        },
        receipts: members.map(m => ({ ...m, commit: sha(300 + m.number) })),
      }
      for (const m of members) state.delivery[`${repo}:${m.number}:${m.head}:${sha(300 + m.number)}:comment`] = "absent"
      expect(run().kind).toBe("comment")
      ancestor = sha(102)
      expect(run().kind).toBe("blocked")
      ancestor = sha(501)
      tree = sha(993)
      expect(run().kind).toBe("blocked")
      tree = sha(999)
      const first = state.landing.receipts[0]
      first.commit = sha(302)
      expect(run().kind).toBe("blocked")
      first.commit = sha(301)
      state.current.originals[4].problems.push("late wait")
      expect(run().kind).toBe("blocked")
      state.current.originals[4].problems.pop()
      state.current.originals[0].closedIssues.push(11)
      expect(run().kind).toBe("blocked")
      state.current.originals[0].closedIssues.pop()
      const checked = combined.checks.head
      combined.checks.head = sha(808)
      expect(run().kind).toBe("blocked")
      combined.checks.head = checked
      for (const m of members) {
        const row = state.current.originals[m.number - 1]
        for (const kind of ["comment", "close-issue", "close-original"]) {
          const action = run()
          expect(action).toMatchObject({ kind, number: m.number, expectedHead: m.head })
          if (!("key" in action)) throw new Error("missing reconciliation")
          if (action.kind === "comment") expect(action.comment).toContain(sha(m.number + 300))
          if (action.kind === "close-issue") expect(action.issue).toBe(m.number + 10)
          expect(run()).toEqual(action)
          state.completed.push(action.key)
          if (action.kind === "comment") state.delivery[action.key] = "present"
          if (action.kind === "close-issue") row.closedIssues.push(action.issue)
        }
        row.state = "CLOSED"
        row.problems.push("already closed by this pilot")
        row.state = "OPEN"
        expect(run().kind).toBe("blocked")
        row.state = "CLOSED"
        row.closedIssues.pop()
        expect(run().kind).toBe("blocked")
        row.closedIssues.push(m.number + 10)
      }
      expect(new Set(state.completed).size).toBe(15)
      expect(run()).toEqual({ kind: "complete" })
      state.delivery[state.completed[0]] = "absent"
      expect(run().kind).toBe("blocked")
      state.delivery[state.completed[0]] = "present"
      state.completed.pop()
      expect(run().kind).toBe("blocked")
      state.completed.push(`${repo}:5:${sha(5)}:${sha(305)}:closed`)
      state.completed.shift()
      expect(run().kind).toBe("blocked")
    })
  })

  it("never treats a queue position, wait or different commit as an invitation to move work", () => {
    const { pulls, read } = fixture()
    const first = pulls[0]
    first.pull.isInMergeQueue = true
    first.pull.mergeQueueEntry = { position: 37 }
    first.pull.autoMergeRequest = null
    first.status = `ouro-pr: https://github.com/${repo}/pull/1 is in the merge queue: position 37, since now.`
    pulls[1].status += "\nouro-pr: It has a standing wait:\nouro-pr: - Waiting on more tests"
    pulls[2].pull.headRefOid = sha(42)
    pulls[3].pull.mergeable = "UNKNOWN"
    pulls[4].pull.autoMergeRequest = null
    const result = inspectPilot(targets, read)
    expect(result.originals[0].position).toBe(37)
    const problems = result.originals.map(o => o.problems.join("; "))
    for (const [index, reason] of [/FIFO/, /wait/, /head/, /mergeable/, /auto-merge/].entries()) {
      expect(problems[index]).toMatch(reason)
    }
  })

  it("requires complete app, event, SHA, pagination and gate evidence", () => {
    const { pulls, read } = fixture()
    pulls[0].checks[0].checkSuite.workflowRun.event = "push"
    pulls[1].runs.check_runs[0].app.id = 34
    pulls[2].runs.check_runs[1].head_sha = sha(80)
    pulls[3].checks[1].conclusion = "SKIPPED"
    pulls[4].runs.total_count++
    for (const o of inspectPilot(targets, read).originals) expect(o.problems.join(" ")).toMatch(/checks/)
    const f = fixture()
    f.pulls[0].pull.commits.nodes[0].commit.statusCheckRollup.state = "PENDING"
    f.pulls[1].pull.commits.nodes[0].commit.statusCheckRollup.contexts.totalCount++
    f.pulls[2].runs.check_runs[0].conclusion = "failure"
    f.pulls[3].runs.check_runs[0].id++
    f.pulls[4].checks[0].status = "QUEUED"
    for (const o of inspectPilot(targets, f.read).originals) expect(o.problems.join(" ")).toMatch(/checks/)
  })

  it("will not hand off forks, multiple authors, probes, changed scope or incomplete links", () => {
    const { pulls, read } = fixture()
    pulls[0].pull.headRepository.nameWithOwner = "elsewhere/project"
    pulls[1].pull.commits.nodes[0].commit.authors.totalCount++
    pulls[2].pull.headRefName = "probe/one"
    pulls[3].pull.files.nodes[0].path = ".github/workflows/new.yml"
    pulls[4].pull.closingIssuesReferences.totalCount++
    for (const o of inspectPilot(targets, read).originals) expect(o.problems.length).toBeGreaterThan(0)
    const f = fixture()
    f.pulls[0].pull.files.nodes[0].path = "file-2/subpath"
    f.pulls[2].pull.files.nodes[0].changeType = "RENAMED"
    f.pulls[3].pull.closingIssuesReferences.nodes[0].repository.nameWithOwner = "other/project"
    f.pulls[4].pull.reviewDecision = "CHANGES_REQUESTED"
    for (const o of inspectPilot(targets, f.read).originals) expect(o.problems.length).toBeGreaterThan(0)
    const g = fixture()
    g.pulls[0].pull.closingIssuesReferences.nodes[0].state = "CLOSED"
    g.pulls[0].pull.closingIssuesReferences.nodes[0].number = 12
    g.pulls[2].pull.closingIssuesReferences.nodes[0].number = 5
    g.pulls[3].pull.labels = page({ name: "probe" })
    g.pulls[4].pull.comments.totalCount = 101
    for (const o of inspectPilot(targets, g.read).originals) expect(o.problems.length).toBeGreaterThan(0)
  })

  it("stops on an invalid selection, stale main, lost rules or unreadable status", () => {
    const f = fixture()
    for (const invalid of [targets.slice(1), [...targets.slice(1), targets[2]], [...targets.slice(1), "6@--help"]]) {
      expect(() => inspectPilot(invalid, f.read)).toThrow(/five/)
    }
    expect(f.calls).toHaveLength(0)
    expect(() => inspectPilot(targets, args => {
      const response = f.read(args)
      if (args[1] === "graphql") f.advanceMain()
      return response
    })).toThrow(/main/)
    expect(() => inspectPilot(targets, args => {
      const response = f.read(args)
      if (args[1] === "graphql" && args.includes("number=5")) f.rules[1].parameters.required_status_checks![0].integration_id++
      return response
    })).toThrow(/rules changed/)
    f.rules.pop()
    expect(() => inspectPilot(targets, f.read)).toThrow(/rules/)
    const g = fixture()
    g.pulls[0].status = "Not understood"
    expect(inspectPilot(targets, g.read).originals[0].problems.join(" ")).toMatch(/status/)
  })
})
