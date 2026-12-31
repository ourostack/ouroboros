const assert = require("node:assert/strict")
const { readFileSync } = require("node:fs")
const { join } = require("node:path")
const { test } = require("node:test")
const { recoverReleaseQueue } = require("./release-queue.cjs")

const workflow = readFileSync(join(__dirname, "../workflows/rust-v2-release.yml"), "utf8").replace(/\r\n/g, "\n")
const recovery = readFileSync(join(__dirname, "../workflows/recover-cancelled-checks.yml"), "utf8").replace(/\r\n/g, "\n")
const target = "build (aarch64-apple-darwin)"
const gate = (conclusion) => ({ name: "Lived-in release gate (strict)", conclusion })
const publisher = (status) => ({ name: "checksums, provenance & release", status })

function fixture() {
  const run = (id, status, head_sha) => ({
    id, status, head_sha, workflow_id: 7, path: ".github/workflows/rust-v2-release.yml",
    event: "push", head_branch: "main", run_attempt: 1, created_at: "2026-12-29T18:00:00Z",
    updated_at: "2026-12-29T18:30:00Z",
    repository: { full_name: "ourostack/ouroboros" }, head_repository: { full_name: "ourostack/ouroboros" },
  })
  const state = {
    incoming: run(30, "pending", "fixed"), older: run(20, "in_progress", "older"),
    failed: { ...run(10, "completed", "failed"), conclusion: "failure" },
    pr: {
      number: 42, title: "Let the scorecard name a new state", body: null, merged_at: "2026-12-29T19:00:00Z", merge_commit_sha: "fixed",
      base: { ref: "main", repo: { full_name: "ourostack/ouroboros" } },
      head: { repo: { full_name: "ourostack/ouroboros" } }, labels: [{ name: "fixes-main" }],
      changed_files: 1,
    },
    // As on 29 December: engine changes nearly always land between two releases.
    oldChanges: { status: "ahead", files: [{ filename: "engine/crates/ouro-daemon/src/lib.rs" }],
      commits: [{ sha: "older" }], total_commits: 1 },
    newChanges: { status: "ahead", files: [{ filename: "engine/tools/lived-in/scorecard.py" }],
      commits: [{ sha: "fixed", commit: { message: "Fix the gate" } }], total_commits: 1 },
    fixFiles: [{ filename: "engine/tools/lived-in/scorecard.py" }],
    jobs: {
      10: [{ name: target, conclusion: "failure", steps: [gate("failure")] }],
      20: [{ name: target, status: "in_progress", steps: [gate(null)] }],
    },
    cancellations: [], log: [], reads: {}, jobReads: [],
  }
  const github = {
    rest: {
      actions: {
        getWorkflow: async ({ workflow_id }) => {
          assert.equal(workflow_id, ".github/workflows/rust-v2-release.yml")
          return { data: { id: 7 } }
        },
        getWorkflowRun: async ({ run_id }) => {
          state.reads[run_id] = (state.reads[run_id] ?? 0) + 1
          const value = run_id === 30 ? state.incoming : run_id === 10 ? state.failed : state.older
          return { data: (run_id !== 30 || state.reads[run_id] > 1) ? (state.nextRuns?.[run_id] ?? value) : value }
        },
        listWorkflowRuns: async ({ status, created }) => {
          let runs = status === "failure" ? (state.failures ?? [state.failed]) :
            status ? (state.active ?? [state.older, state.incoming]).filter((run) => run.status === status) :
              (state.recent ?? [state.failed])
          if (created) runs = runs.filter((run) => run.created_at >= created.slice(2))
          return { data: { workflow_runs: runs, total_count: state.historyTotal ?? runs.length } }
        },
        listJobsForWorkflowRunAttempt: async ({ run_id, attempt_number }) => {
          state.jobReads.push({ run_id, attempt_number })
          return { data: state.jobs[run_id] }
        },
        cancelWorkflowRun: async (params) => {
          state.cancellations.push(params)
          if (state.race) state.race()
          else {
            state.older.status = "completed"
            state.incoming.status = "in_progress"
          }
        },
      },
      repos: {
        listPullRequestsAssociatedWithCommit: async ({ commit_sha }) => {
          const others = Object.values(state.others ?? {}).map(({ pr }) => pr).filter((pr) => pr.merge_commit_sha === commit_sha)
          return { data: others.length || commit_sha !== "fixed" ? others : (state.pulls ?? [state.pr]) }
        },
        compareCommitsWithBasehead: async ({ basehead }) => {
          const data = { "failed...older": state.oldChanges, [`older...${state.incoming.head_sha}`]: state.newChanges }[basehead] ??
            // What changed after a fix landed.
            (["fixed", ...Object.values(state.others ?? {}).map(({ pr }) => pr.merge_commit_sha)]
              .some((sha) => basehead === `${sha}...${state.incoming.head_sha}`) ? { status: "ahead", files: state.since ?? [] } : undefined)
          assert.ok(data, `unexpected comparison ${basehead}`)
          return { data }
        },
      },
      pulls: {
        get: async ({ pull_number }) => {
          const other = state.others?.[pull_number]
          if (other) {
            other.reads = (other.reads ?? 0) + 1
            return { data: other.reads === 1 ? other.pr : (other.nextPr ?? other.pr) }
          }
          state.prReads = (state.prReads ?? 0) + 1
          return { data: state.prReads === 1 ? (state.detailsPr ?? state.pr) : (state.nextPr ?? state.pr) }
        },
        listFiles: async ({ pull_number }) => ({ data: state.others?.[pull_number]?.files ?? state.fixFiles }),
      },
    },
    paginate: async (method, params) => {
      const { data } = await method(params)
      return data.workflow_runs ?? data
    },
  }
  const context = {
    eventName: "workflow_run", repo: { owner: "ourostack", repo: "ouroboros" },
    payload: { action: "requested", workflow_run: { id: 30 } },
  }
  return { state, github, context, core: { info: (text) => state.log.push(text) } }
}

/** Another labelled pull request, merged as `sha` into the range `changes`. */
function alsoMerged(state, changes, number, sha, filename, more = {}) {
  const pr = { ...state.pr, number, merge_commit_sha: sha, changed_files: 1, title: "Another fix", ...more }
  state.others = { ...state.others, [number]: { pr, files: [{ filename }] } }
  if (changes.commits.every((commit) => commit.sha !== sha)) {
    changes.commits.push({ sha, commit: { message: "Another fix" } })
    changes.total_commits += 1
  }
  changes.files = [...changes.files, { filename }]
}

test("a known-doomed predecessor yields the serialized slot to its marked gate fix", async () => {
  const input = fixture()
  assert.deepEqual(await recoverReleaseQueue(input), { outcome: "cancel-requested", runId: 20, fixRunId: 30 })
  assert.deepEqual(input.state.cancellations, [{ owner: "ourostack", repo: "ouroboros", run_id: 20 }])
  assert.equal(input.state.incoming.status, "in_progress")
  assert.match(input.state.log[0], /stop pre-publication run 20 for gate-fix run 30/)
})

for (const [name, change] of [
  ["ordinary merge", (s) => { s.pr.labels = [] }],
  ["not merged", (s) => { s.pr.merged_at = null }],
  ["different merged head", (s) => { s.pr.merge_commit_sha = "other" }],
  ["different base branch", (s) => { s.pr.base.ref = "other" }],
  ["different base repository", (s) => { s.pr.base.repo.full_name = "other/repo" }],
  ["fork", (s) => { s.pr.head.repo.full_name = "other/repo" }],
  ["deleted head repository", (s) => { s.pr.head.repo = null }],
  ["missing association", (s) => { s.pulls = [] }],
  ["ambiguous association", (s) => { s.pulls = [s.pr, s.pr] }],
  ["already running fix", (s) => { s.incoming.status = "in_progress" }],
  ["workflow dispatch including startup-only", (s) => { s.incoming.event = "workflow_dispatch" }],
  ["other branch", (s) => { s.incoming.head_branch = "other" }],
  ["another workflow", (s) => { s.incoming.workflow_id = 8 }],
  ["another workflow path", (s) => { s.incoming.path = "other.yml" }],
  ["rerun", (s) => { s.incoming.run_attempt = 2 }],
  ["foreign repository", (s) => { s.incoming.repository.full_name = "other/repo" }],
  ["missing repository", (s) => { delete s.incoming.repository }],
  ["foreign head", (s) => { s.incoming.head_repository.full_name = "other/repo" }],
  ["missing head repository", (s) => { delete s.incoming.head_repository }],
  ["no holder", (s) => { s.active = [] }],
  ["ambiguous holders", (s) => { s.active = [s.older, { ...s.older, id: 21, status: "queued" }] }],
  ["an older release that waits for the queue holds nothing", (s) => { s.older.status = "pending" }],
  ["newer holder", (s) => { s.older.id = 40 }],
  ["unrelated active dispatch", (s) => { s.older.event = "workflow_dispatch" }],
  ["no failed release", (s) => { s.failures = [] }],
  ["failure is newer", (s) => { s.failed.id = 25 }],
  ["failure was rerun", (s) => { s.failed.run_attempt = 2 }],
  ["no strict gate failure", (s) => { s.jobs[10][0].steps = [gate("success")] }],
  ["no failed job steps", (s) => { delete s.jobs[10][0].steps }],
  ["other target failed", (s) => { s.jobs[10][0].name = "other" }],
  ["another step failed", (s) => { s.jobs[10][0].steps.push({ name: "Compile", conclusion: "failure" }) }],
  ["another failed job has no diagnostic steps", (s) => { s.jobs[10].push({ name: "Unknown", conclusion: "startup_failure" }) }],
  ["the predecessor already changed what the fix changes", (s) => { s.oldChanges.files = s.fixFiles }],
  ["what the fix changes was renamed away", (s) => {
    s.oldChanges.files = [{ filename: "docs/old.py", previous_filename: s.fixFiles[0].filename }]
  }],
  ["the fix renames what the predecessor changed", (s) => {
    s.fixFiles = [{ filename: "engine/tools/lived-in/new.py", previous_filename: s.oldChanges.files[0].filename }]
    s.newChanges.files = s.fixFiles
  }],
  ["the predecessor carries a labelled fix that links the failure", (s) => {
    alsoMerged(s, s.oldChanges, 43, "older", "engine/crates/core/src/lib.rs",
      { body: "See https://github.com/ourostack/ouroboros/actions/runs/10/job/5." })
  }],
  ["the predecessor changes the gate without a label", (s) => {
    s.oldChanges.files.push({ filename: "engine/tools/lived-in/scenarios.py" })
  }],
  ["the predecessor changes the workflow that runs the gate", (s) => {
    s.oldChanges.files.push({ filename: ".github/workflows/rust-v2-release.yml" })
  }],
  ["the file the fix changes was changed again", (s) => { s.since = s.fixFiles }],
  ["what followed the fix can't be read", (s) => { s.since = Array.from({ length: 300 }, () => ({ filename: "docs/a" })) }],
  ...[
    ["links nothing", "The release failed the lived-in gate."],
    ["links its own dry run", "https://github.com/ourostack/ouroboros/actions/runs/99"],
  ].map(([what, body]) => [`the predecessor carries a labelled engine change that ${what}`, (s) => {
    alsoMerged(s, s.oldChanges, 43, "older", "engine/crates/core/src/state.rs", { body })
  }]),
  ["a labelled engine fix that links a failure cured since", (s) => {
    s.fixFiles = [{ filename: "engine/tools/package-release.py" }]
    s.newChanges.files = s.fixFiles
    s.pr.body = "Unlike https://github.com/ourostack/ouroboros/actions/runs/3, this is about packaging."
    s.recent = [s.failed, { ...s.failed, id: 5, conclusion: "success" }, { ...s.failed, id: 3 }]
    s.jobs[3] = s.jobs[10]
    s.jobs[5] = [{ name: target, steps: [gate("success")] }]
  }],
  ["the fix was taken back in part", (s) => {
    s.fixFiles = [...s.fixFiles, { filename: "engine/tools/lived-in/agent_run.py" }]
    s.pr.changed_files = 2
  }],
  ...["README.md", "test_run_lived_in.py", "score_mixed_replies.py"].map((file) => [`a labelled change to the gate's ${file} alone`, (s) => {
    s.fixFiles = [{ filename: `engine/tools/lived-in/${file}` }]
    s.newChanges.files = [...s.fixFiles, { filename: "engine/crates/core/src/other.rs" }]
  }]),
  ...[
    ["a release that failed elsewhere", {}, [{ name: target, conclusion: "failure", steps: [{ name: "Notarize", conclusion: "failure" }] }]],
    ["a release that passed", { conclusion: "success" }, [{ name: target, steps: [gate("failure")] }]],
    ["a pull request's failed dry run", { event: "pull_request" }, [{ name: target, steps: [gate("failure")] }]],
  ].map(([what, run, jobs]) => [`a labelled engine fix that links ${what}`, (s) => {
    s.fixFiles = [{ filename: "engine/tools/package-release.py" }]
    s.newChanges.files = s.fixFiles
    s.pr.body = "https://github.com/ourostack/ouroboros/actions/runs/3"
    s.recent = [s.failed, { ...s.failed, id: 3, ...run }]
    s.jobs[3] = jobs
  }]),
  ["the fix was reverted before the waiting head", (s) => {
    s.newChanges.files = [{ filename: "engine/crates/core/src/other.rs" }]
  }],
  ["a labelled fix for the Windows start-up check", (s) => {
    s.fixFiles = [{ filename: "engine/tools/lived-in/windows_startup.py" }]
    s.newChanges.files = s.fixFiles
  }],
  ["a labelled engine fix that only mentions the gate and an unrelated run", (s) => {
    s.fixFiles = [{ filename: "engine/senses/sense-x/tests/flaky.rs" }]
    s.newChanges.files = s.fixFiles
    s.pr.body = "The lived-in gate is not affected. https://github.com/ourostack/ouroboros/actions/runs/99"
  }],
  ["the predecessor's own fixes are ambiguous", (s) => {
    alsoMerged(s, s.oldChanges, 43, "older", "engine/crates/core/src/a.rs")
    alsoMerged(s, s.oldChanges, 44, "older", "engine/crates/core/src/b.rs")
  }],
  ["a labelled fix for something else in the engine", (s) => {
    s.fixFiles = [{ filename: "engine/senses/sense-x/tests/flaky.rs" }]
    s.newChanges.files = s.fixFiles
  }],
  ...[42, 43].flatMap((fault) => [
    [`of two fixes, ${fault} changes what the predecessor changed`, (s) => {
      alsoMerged(s, s.newChanges, 43, "second", "engine/tools/lived-in/agent_run.py")
      s.oldChanges.files = [{ filename: "engine/crates/core/src/shared.rs" }]
      const files = fault === 42 ? s.fixFiles : s.others[43].files
      files.push(...s.oldChanges.files)
      s.newChanges.files.push(...s.oldChanges.files)
      ;(fault === 42 ? s.pr : s.others[43].pr).changed_files = 2
    }],
    [`of two fixes, ${fault} loses its label during inspection`, (s) => {
      alsoMerged(s, s.newChanges, 43, "second", "engine/tools/lived-in/agent_run.py")
      if (fault === 42) s.nextPr = { ...s.pr, labels: [] }
      else s.others[43].nextPr = { ...s.others[43].pr, labels: [] }
    }],
  ]),
  ["missing predecessor commit evidence", (s) => { delete s.oldChanges.commits }],
  ["incomplete predecessor commit evidence", (s) => { s.oldChanges.total_commits = 2 }],
  ["unrelated marked fix", (s) => { s.newChanges.files = [{ filename: "docs/readme.md" }] }],
  ["the marker belongs to an unrelated change in the range", (s) => { s.fixFiles = [{ filename: "docs/readme.md" }] }],
  ["the marked fix file list is incomplete", (s) => { s.pr.changed_files = 2 }],
  ["the initial fix details disagree", (s) => { s.detailsPr = { ...s.pr, labels: [] } }],
  ["non-ancestor predecessor", (s) => { s.oldChanges.status = "diverged" }],
  ["non-ancestor fix", (s) => { s.newChanges.status = "behind" }],
  ["missing comparison evidence", (s) => { delete s.oldChanges.files }],
  ["missing commit evidence", (s) => { delete s.newChanges.commits }],
  ["incomplete commit evidence", (s) => { s.newChanges.total_commits = 2 }],
  ["no commits with a fix", (s) => { s.newChanges.commits = []; s.newChanges.total_commits = 0 }],
  ["GitHub's truncated file-list boundary", (s) => { s.oldChanges.files = Array.from({ length: 300 }, () => ({ filename: "docs/a" })) }],
  ["later passing release", (s) => {
    s.recent = [{ ...s.failed, id: 15 }]
    s.jobs[15] = [{ name: target, steps: [gate("success")] }]
  }],
  ["publication waits for a machine", (s) => { s.jobs[20].push(publisher("queued")) }],
  ["publication started", (s) => { s.jobs[20].push(publisher("in_progress")) }],
  ["the supposedly doomed gate already passed", (s) => { s.jobs[20][0].steps = [gate("success")] }],
  ["the gate's build passed and its steps are missing", (s) => { s.jobs[20] = [{ name: target, conclusion: "success" }] }],
  ["no live job evidence", (s) => { s.jobs[20] = [] }],
  ["label removed during inspection", (s) => { s.nextPr = { ...s.pr, labels: [] } }],
  ["fix started during inspection", (s) => { s.nextRuns = { 30: { ...s.incoming, status: "in_progress" } } }],
  ["predecessor ended during inspection", (s) => { s.nextRuns = { 20: { ...s.older, status: "completed" } } }],
  ["predecessor rerun during inspection", (s) => { s.nextRuns = { 20: { ...s.older, run_attempt: 2 } } }],
  ["predecessor identity changed", (s) => { s.nextRuns = { 20: { ...s.older, head_sha: "other" } } }],
  ["failed reference was rerun", (s) => { s.nextRuns = { 10: { ...s.failed, run_attempt: 2 } } }],
  ["failed reference is running again", (s) => { s.nextRuns = { 10: { ...s.failed, status: "in_progress" } } }],
  ["failed reference is now green", (s) => { s.nextRuns = { 10: { ...s.failed, conclusion: "success" } } }],
]) {
  test(`leaves the queue unchanged: ${name}`, async () => {
    const input = fixture()
    change(input.state)
    assert.equal((await recoverReleaseQueue(input)).outcome, "skipped")
    assert.deepEqual(input.state.cancellations, [])
    assert.match(input.state.log[0], /Release queue unchanged:/)
  })
}

test("the queue of 29 December: the holder waits for machines and changed other engine files", async () => {
  const input = fixture()
  // The fix's release was asked for while no job of the older one had a machine yet.
  input.state.older.status = "queued"
  input.state.jobs[20] = [{ name: "resolve release version", status: "queued" },
    { name: "Windows startup dry-run", status: "completed", conclusion: "skipped" }]
  input.state.oldChanges.files = ["src/heart/schedule_tools.rs", "src/senses/events.rs", "tests/events.rs"]
    .map((name) => ({ filename: `engine/crates/ouro-daemon/${name}` }))
  input.state.fixFiles = ["run_lived_in.py", "test_run_lived_in.py"].map((name) => ({ filename: `engine/tools/lived-in/${name}` }))
  input.state.newChanges.files = input.state.fixFiles
  input.state.pr.changed_files = 2
  assert.deepEqual(await recoverReleaseQueue(input), { outcome: "cancel-requested", runId: 20, fixRunId: 30 })
})

test("a fix in the engine itself counts when it links a failed release", async () => {
  const input = fixture()
  input.state.fixFiles = [{ filename: "engine/crates/core/src/state.rs" }]
  input.state.newChanges.files = input.state.fixFiles
  input.state.pr.body = "The release failed: https://github.com/ourostack/ouroboros/actions/runs/10"
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
})

test("a fix counts when it links an earlier release that failed the gate the same way", async () => {
  const input = fixture()
  input.state.fixFiles = [{ filename: "engine/crates/core/src/state.rs" }]
  input.state.newChanges.files = input.state.fixFiles
  input.state.pr.body = "https://github.com/ourostack/ouroboros/actions/runs/3"
  input.state.recent = [input.state.failed, { ...input.state.failed, id: 5 }, { ...input.state.failed, id: 3 }]
  input.state.jobs[3] = input.state.jobs[5] = input.state.jobs[10]
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
})

for (const unrelated of [false, true]) {
  test(`a fix ${unrelated ? "beside an unrelated revert" : "that is itself a revert"} still counts`, async () => {
    const input = fixture()
    const { newChanges } = input.state
    const revert = { message: 'Revert "Count each mixed reply once"' }
    if (unrelated) {
      newChanges.commits.push({ sha: "undo", commit: revert })
      newChanges.total_commits = 2
      input.state.since = [{ filename: "engine/crates/core/src/reply.rs" }]
    } else newChanges.commits[0].commit = revert
    assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
  })
}

for (const [name, first] of [["before", true], ["after", false]]) {
  test(`a labelled fix for something else ${name} the gate's fix changes nothing`, async () => {
    const input = fixture()
    alsoMerged(input.state, input.state.newChanges, 43, "second", "src/heart/x.ts")
    if (first) input.state.newChanges.commits.reverse()
    assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
  })
}

test("a labelled fix outside the engine doesn't make the predecessor look cured", async () => {
  const input = fixture()
  alsoMerged(input.state, input.state.oldChanges, 43, "older", "src/heart/x.ts", { body: "https://github.com/ourostack/ouroboros/actions/runs/10" })
  input.state.oldChanges.files.push({ filename: "engine/tools/lived-in/windows_startup.ps1" })
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
})

test("a test of the gate in the predecessor doesn't make it look cured", async () => {
  const input = fixture()
  input.state.oldChanges.files.push({ filename: "engine/tools/lived-in/test_agent_lifetime.py" })
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
})

test("a linked failure still counts on the system where the gate hasn't passed since", async () => {
  const input = fixture()
  const linux = "build (x86_64-unknown-linux-gnu)"
  input.state.fixFiles = [{ filename: "engine/crates/core/src/state.rs" }]
  input.state.newChanges.files = input.state.fixFiles
  input.state.pr.body = "https://github.com/ourostack/ouroboros/actions/runs/3"
  input.state.recent = [input.state.failed, { ...input.state.failed, id: 5 }, { ...input.state.failed, id: 3 }]
  input.state.jobs[3] = [linux, target].map((name) => ({ name, conclusion: "failure", steps: [gate("failure")] }))
  input.state.jobs[5] = [{ name: linux, steps: [gate("success")] }, input.state.jobs[10][0]]
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
})

test("the gate's README in both releases doesn't make the predecessor look cured", async () => {
  const input = fixture()
  const readme = { filename: "engine/tools/lived-in/README.md" }
  input.state.fixFiles.push(readme)
  input.state.pr.changed_files = 2
  input.state.oldChanges.files.push(readme)
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
})

test("a holder that gets its first machine between the two reads is one holder", async () => {
  const input = fixture()
  const list = input.github.rest.actions.listWorkflowRuns
  input.github.rest.actions.listWorkflowRuns = async (params) => params.status === "queued" ?
    { data: { workflow_runs: [{ ...input.state.older, status: "queued" }], total_count: 1 } } : list(params)
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
})

test("a run that starts while the history is read doesn't stop the recovery", async () => {
  const input = fixture()
  input.state.recent = [{ ...input.state.failed, id: 31, event: "pull_request" }, input.state.failed, input.state.failed]
  input.state.historyTotal = 1
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
})

test("only requested workflow events can act", async () => {
  for (const change of [
    (c) => { c.eventName = "pull_request" },
    (c) => { c.payload.action = "completed" },
  ]) {
    const input = fixture()
    change(input.context)
    assert.equal((await recoverReleaseQueue(input)).outcome, "skipped")
    assert.deepEqual(input.state.cancellations, [])
  }
})

test("accepts queue-fix markers, identical commits, optional job steps and unrelated completed runs", async () => {
  const input = fixture()
  input.state.pr.labels = [{ name: "priority" }, { name: "fixes-the-queue" }]
  input.state.oldChanges = { status: "identical", files: [], commits: [], total_commits: 0 }
  input.state.newChanges.files.push({ filename: "engine/Cargo.lock" })
  input.state.jobs[10].push({ name: "Unrelated" })
  input.state.jobs[20] = [{ name: "Resolve" }, { name: target }]
  input.state.recent = [
    { ...input.state.failed, id: 15 }, { ...input.state.failed, id: 16 },
    { ...input.state.failed, id: 17, event: "pull_request" },
  ]
  input.state.jobs[15] = [{ name: "other", steps: [gate("success")] }]
  input.state.jobs[16] = [{ name: target }, { name: target, steps: [gate("failure")] }]
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
})

for (const [name, event, run_attempt] of [
  ["a later successful rerun", "push", 2],
  ["a successful manual main gate", "workflow_dispatch", 1],
]) {
  test(`${name} invalidates the historical failure`, async () => {
    const input = fixture()
    input.state.recent = [{ ...input.state.failed, id: 15, event, run_attempt }]
    input.state.jobs[15] = [{ name: target, steps: [gate("success")] }]
    assert.equal((await recoverReleaseQueue(input)).outcome, "skipped")
    assert.deepEqual(input.state.cancellations, [])
    if (run_attempt === 1) assert.ok(input.state.jobReads.some((read) => read.run_id === 15 && read.attempt_number === run_attempt))
  })
}

test("an ordinary successor keeps an already-merged gate fix eligible without authorizing routine merges alone", async () => {
  const input = fixture()
  input.state.incoming.head_sha = "ordinary"
  input.state.newChanges.commits.push({ sha: "ordinary", commit: { message: "Ordinary" } })
  input.state.newChanges.total_commits = 2
  input.github.rest.repos.listPullRequestsAssociatedWithCommit = async ({ commit_sha }) => ({
    data: commit_sha === "fixed" ? [input.state.pr] : [{ ...input.state.pr, merge_commit_sha: "ordinary", labels: [] }],
  })
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
  assert.equal(input.state.incoming.status, "in_progress")
})

for (const [name, updated_at, failedTime] of [
  ["a later successful attempt on an older-created run", "2026-12-29T18:45:00Z", "2026-12-29T18:30:00Z"],
  ["a rerun whose completion order is unknown", undefined, "2026-12-29T18:30:00Z"],
  ["a reference whose completion order is unknown", "2026-12-29T18:45:00Z", undefined],
]) {
  test(`${name} prevents cancellation`, async () => {
    const input = fixture()
    input.state.failed.updated_at = failedTime
    input.state.recent = [{
      ...input.state.failed, id: 5, run_attempt: 2, head_sha: input.state.failed.head_sha,
      created_at: "2026-12-28T17:00:00Z", updated_at,
    }]
    input.state.jobs[5] = [{ name: target, steps: [gate("success")] }]
    assert.equal((await recoverReleaseQueue(input)).outcome, "skipped")
    assert.deepEqual(input.state.cancellations, [])
  })
}

test("a successful old attempt completed before the reference failure does not invalidate it", async () => {
  const input = fixture()
  input.state.recent = [{ ...input.state.failed, id: 5, run_attempt: 2, updated_at: "2026-12-29T18:00:00Z" }]
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
  assert.ok(!input.state.jobReads.some((read) => read.run_id === 5))
})

test("an intermediate successful attempt hidden by a later failed attempt prevents cancellation", async () => {
  const input = fixture()
  input.state.recent = [{
    ...input.state.failed, id: 5, run_attempt: 3, updated_at: "2026-12-29T19:00:00Z",
  }]
  input.state.jobs[5] = [{ name: target, steps: [] }]
  assert.equal((await recoverReleaseQueue(input)).outcome, "skipped")
  assert.deepEqual(input.state.cancellations, [])
  assert.ok(!input.state.jobReads.some((read) => read.run_id === 5))
})

for (const status of ["queued", "pending", "in_progress"]) {
  test(`a ${status} rerun cannot hide an intermediate successful attempt`, async () => {
    const input = fixture()
    input.state.recent = [{
      ...input.state.failed, id: 5, run_attempt: 3, status, updated_at: "2026-12-29T19:00:00Z",
    }, input.state.incoming]
    assert.equal((await recoverReleaseQueue(input)).outcome, "skipped")
    assert.deepEqual(input.state.cancellations, [])
    assert.ok(!input.state.jobReads.some((read) => read.run_id === 5))
  })
}

test("ordinary active history records do not veto qualified recovery", async () => {
  const input = fixture()
  input.state.recent = [input.state.failed, input.state.incoming, input.state.older]
  assert.equal((await recoverReleaseQueue(input)).outcome, "cancel-requested")
})

test("a truncated history cannot establish the absence of a later successful older rerun", async () => {
  const input = fixture()
  input.state.historyTotal = 1001
  assert.equal((await recoverReleaseQueue(input)).outcome, "skipped")
  assert.deepEqual(input.state.cancellations, [])
})

test("unfiltered history beyond the filtered search cap still inspects older reruns", async () => {
  const input = fixture()
  input.state.recent = [
    ...Array.from({ length: 1000 }, (_, index) => ({ ...input.state.failed, id: 100 + index, event: "pull_request" })),
    { ...input.state.failed, id: 5, run_attempt: 3, updated_at: "2026-12-29T19:00:00Z" },
  ]
  const list = input.github.rest.actions.listWorkflowRuns
  input.github.rest.actions.listWorkflowRuns = async (params) => {
    if (params.status === undefined) {
      for (const filter of ["branch", "event", "created", "head_sha", "actor", "check_suite_id"]) {
        assert.equal(params[filter], undefined)
      }
    }
    return list(params)
  }
  assert.equal((await recoverReleaseQueue(input)).outcome, "skipped")
  assert.deepEqual(input.state.cancellations, [])
})

test("duplicate pagination records are incomplete evidence", async () => {
  const input = fixture()
  input.state.recent = [input.state.failed, input.state.failed]
  assert.equal((await recoverReleaseQueue(input)).outcome, "skipped")
  assert.deepEqual(input.state.cancellations, [])
})

test("API read errors are explicit and cannot cancel releases", async () => {
  const input = fixture()
  input.github.rest.repos.compareCommitsWithBasehead = async () => { throw new Error("evidence unavailable") }
  await assert.rejects(recoverReleaseQueue(input), /evidence unavailable/)
  assert.deepEqual(input.state.cancellations, [])
})

test("a refused cancellation is not reported as recovery", async () => {
  const input = fixture()
  input.github.rest.actions.cancelWorkflowRun = async () => { throw new Error("cancel refused") }
  await assert.rejects(recoverReleaseQueue(input), /cancel refused/)
  assert.deepEqual(input.state.cancellations, [])
})

test("the names this relies on are the workflow's own", () => {
  assert.match(workflow, /^    name: checksums, provenance & release\n    needs: \[resolve-version, build-binaries, build-container\]/m)
  const builds = workflow.split("\n  build-binaries:\n")[1].split("\n  build-container:\n")[0]
  assert.match(builds, /^    name: build \(\$\{\{ matrix\.target \}\}\)$/m)
  assert.match(builds, /^      - name: Lived-in release gate \(strict\)\n        if: matrix\.lived_in$/m)
  const gated = [...builds.matchAll(/target: (\S+)\n(?:(?!target:)[\s\S])*?lived_in: true/g)].map(([, name]) => name)
  assert.deepEqual(gated.sort(), ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"])
  assert.match(workflow, /run: python engine\/tools\/lived-in\/windows_startup\.py/)
})

test("the watcher remains outside release serialization, uses existing privileges and only trusted code", () => {
  assert.match(workflow, /group: rust-v2-release-\$\{\{ github.ref \}\}/)
  assert.match(workflow, /cancel-in-progress: \$\{\{ github.event_name == 'pull_request' \}\}/)
  assert.match(recovery, /workflows: \[coverage-gate, ax-xray, rust-v2-release\]/)
  assert.match(recovery, /types: \[requested, completed\]/)
  assert.match(recovery, /^  workflow_dispatch:\n\npermissions:/m)
  assert.match(recovery, /^      - \.github\/workflows\/coverage\.yml\n  workflow_dispatch:/m)
  assert.match(recovery, /github.event.action == 'completed' && github.event.workflow_run.name != 'rust-v2-release'/)
  assert.match(recovery, /github.event.action == 'requested' && github.event.workflow_run.name == 'rust-v2-release' && github.event.workflow_run.event == 'push'/)
  assert.match(recovery, /ref: \$\{\{ github.event.repository.default_branch \}\}/)
  assert.doesNotMatch(recovery, /pull_request_target|download-artifact|secrets\.|schedule:/)
  assert.match(recovery, /--test-coverage-lines=100 --test-coverage-branches=100 --test-coverage-functions=100\n\s+\.github\/scripts\/release-queue.node-test.cjs/)
})
