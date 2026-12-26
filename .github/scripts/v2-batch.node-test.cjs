const assert = require("node:assert/strict")
const { execFileSync } = require("node:child_process")
const { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } = require("node:fs")
const { join } = require("node:path")
const { test } = require("node:test")
const { authorize, batch, reserve, observedPublication } = require("./v2-batch.cjs")

function workflow(name) {
  const file = join(__dirname, `../workflows/${name}.yml`)
  return JSON.parse(execFileSync("ruby", ["-ryaml", "-rjson", "-e",
    "puts JSON.generate(YAML.load_file(ARGV[0], aliases: true))", file]))
}

const release = workflow("rust-v2-release")
const scheduler = workflow("rust-v2-batches")
const builds = release.jobs["build-binaries"]
const bot = "github-actions[bot]"
const repo = { owner: "ourostack", repo: "ouroboros" }
const source = { full_name: "ourostack/ouroboros" }
const start = Date.parse("2026-12-25T12:00:00Z")
const time = minutes => new Date(start + minutes * 60_000).toISOString()

// All refs live in a throwaway repository with no remote. Only the API double below can
// create a ref or accept a dispatch; no token, gh, network or Actions runner is involved.
function fixture(t) {
  const cwd = mkdtempSync(join(process.cwd(), ".v2-batch-"))
  t.after(() => rmSync(cwd, { recursive: true }))
  const git = (...args) => execFileSync("git", ["-c", "user.name=Test", "-c", "user.email=test@example.invalid",
    "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", ...args], { cwd, encoding: "utf8" }).trim()
  git("init", "-q", "-b", "main")
  mkdirSync(join(cwd, "engine"))
  const prs = new Map()
  const state = {
    git, cwd, prs, dispatches: [], runs: [], issues: [], calls: [], output: [], failed: [], releases: new Map(),
    origins: new Map(), receipts: new Map(), artifacts: new Map(), protected: true, jobs: [], comments: [], runId: 100,
  }
  const core = { info: s => state.output.push(s), warning: s => state.output.push(s), setFailed: s => state.failed.push(s) }
  state.merge = (number, minutes, path = "engine/fix", value = String(number)) => {
    writeFileSync(join(cwd, path), value)
    git("add", path)
    git("commit", "-qm", `change ${number}`)
    const sha = git("rev-parse", "HEAD")
    prs.set(sha, { number, merged_at: time(minutes), merge_commit_sha: sha, base: { ref: "main", repo: source } })
    return sha
  }
  state.run = (tag, conclusion, actor = bot) => {
    const run = {
      head_branch: tag, head_sha: git("rev-parse", `${tag}^{commit}`), event: actor === bot ? "workflow_dispatch" : "push",
      actor: { login: actor }, id: state.runs.length + 1, run_attempt: 1, html_url: `https://example.invalid/run/${tag}`,
      created_at: time(41),
      status: conclusion ? "completed" : "in_progress", conclusion,
    }
    state.runs.unshift(run)
    return run
  }
  state.publish = (tag, minutes) => {
    const names = builds.strategy.matrix.include.map(({ target, format }) => `ouro-v2-${tag}-${target}.${format}`)
    const data = { tag_name: tag, draft: false, target_commitish: "main", published_at: time(minutes),
      assets: [...names, "SHA256SUMS.txt"].map(name => ({ name, state: "uploaded", size: 1, updated_at: time(minutes) })) }
    state.releases.set(tag, data)
    return data
  }
  state.base = state.merge(1, -120)
  git("tag", "-a", "v2-alpha.9", "-m", "previous")
  state.run("v2-alpha.9", "success", "owner")
  state.publish("v2-alpha.9", -60)
  const github = {
    paginate: async (method, params) => method(params),
    rest: {
      repos: {
        getBranch: async () => ({ data: { protected: state.protected, commit: { sha: git("rev-parse", "main") } } }),
        compareCommits: async ({ base, head }) => ({ data: { merge_base_commit: { sha: git("merge-base", base, head) } } }),
        getReleaseByTag: async ({ tag }) => {
          if (state.readError && (!state.readError.tag || state.readError.tag === tag)) throw state.readError
          if (!state.releases.has(tag)) throw Object.assign(Error("not found"), { status: 404 })
          return { data: state.releases.get(tag) }
        },
        listPullRequestsAssociatedWithCommit: async ({ commit_sha }) => {
          if (state.denied?.sha === commit_sha) throw state.denied.error
          return [prs.get(commit_sha)].filter(Boolean)
        },
      },
      git: {
        getRef: async ({ ref }) => ({ data: { object: { type: git("cat-file", "-t", `refs/${ref}`), sha: git("rev-parse", `refs/${ref}`) } } }),
        listMatchingRefs: async () => ({ data: state.live ?? git("tag", "-l", "v2-*").split("\n")
          .map(tag => ({ ref: `refs/tags/${tag}`, object: { type: git("cat-file", "-t", tag), sha: git("rev-parse", tag) } })) }),
        getTag: async ({ tag_sha }) => ({ data: state.receipts.get(tag_sha) }),
        createTag: async ({ tag, message, object, type }) => {
          const receipt = { tag, message, object: { sha: object, type } }
          const sha = execFileSync("git", ["mktag"], { cwd, encoding: "utf8",
            input: `object ${object}\ntype ${type}\ntag ${tag}\ntagger Test <test@example.invalid> 1700000000 +0000\n\n${message}\n` }).trim()
          state.receipts.set(sha, receipt)
          return { data: { sha } }
        },
        createRef: async ({ ref, sha }) => {
          const tag = ref.slice("refs/tags/".length)
          if (state.race) state.race(tag)
          if (git("tag", "-l", tag)) throw Error("ref already exists")
          git("update-ref", ref, sha, "")
          state.calls.push(ref)
        },
      },
      actions: {
        getWorkflowRun: async ({ run_id }) => ({ data: state.origins.get(run_id) }),
        listWorkflowRunArtifacts: async ({ run_id }) => state.artifacts.get(run_id) ?? [],
        listWorkflowRuns: async ({ head_sha }) => state.runs.filter(r => r.head_sha === head_sha),
        getWorkflowRunAttempt: async ({ run_id, attempt_number }) => {
          const run = state.runs.find(r => r.id === run_id)
          if (run.missingConclusion) throw Object.assign(Error("denied"), { status: 403 })
          return { data: { conclusion: run.conclusions?.[attempt_number] ?? "success" } }
        },
        listJobsForWorkflowRunAttempt: async ({ run_id, attempt_number }) => {
          const run = state.runs.find(r => r.id === run_id)
          if (run.missingAttempt === attempt_number) throw Object.assign(Error("jobs unavailable"), { status: 503 })
          const at = run.uploaded ?? state.releases.get(run.head_branch)?.published_at
          return run.attempts?.[attempt_number] ?? [
            ...(run.event === "workflow_dispatch" ? state.jobs : []),
            { name: "checksums, provenance & release", conclusion: run.conclusion,
              steps: [{ name: release.jobs.release.steps.at(-1).name, conclusion: run.published ?? run.conclusion,
                started_at: at, completed_at: at }] },
          ]
        },
        createWorkflowDispatch: async params => {
          if (state.beforeDispatch) throw Error("lost before dispatch")
          state.dispatches.push(params)
          const run = state.run(params.ref, null)
          run.display_title = `Publish ${params.ref} (${params.inputs.batch_object})`
          if (state.afterDispatch) throw Error("lost response")
        },
      },
      issues: {
        listForRepo: async params => state.issues.filter(i => i.state === params.state),
        listComments: async ({ issue_number }) => state.comments.filter(c => c.issue_number === issue_number),
        createComment: async params => state.comments.push({ ...params, user: { login: bot } }),
        create: async ({ title, body }) => {
          const data = { number: state.issues.length + 1, title, body, state: "open" }
          state.issues.push(data)
          return { data }
        },
        update: async ({ issue_number, body }) => { state.issues[issue_number - 1].body = body },
      },
    },
  }
  state.tick = async (minutes, sha = git("rev-parse", "HEAD")) => {
    const context = { repo, eventName: "schedule", ref: "refs/heads/main", sha, runId: ++state.runId }
    state.origins.set(context.runId, { repository: source, head_repository: source, head_branch: "main",
      path: ".github/workflows/rust-v2-batches.yml", event: "schedule", head_sha: sha })
    const input = { github, context, core, cwd, now: Date.parse(time(minutes)) }
    const plan = await batch(input)
    if (plan?.object) {
      const name = `v2-reservation-${plan.tag}-${sha}-${plan.object}`
      if (!state.uploadFailed) state.artifacts.set(context.runId, [{ name, expired: false, workflow_run: { id: context.runId, head_sha: sha } }])
      return reserve({ ...input, plan })
    }
  }
  state.verify = (overrides = {}) => authorize({ github, context: {
    repo, sha: git("rev-parse", "v2-alpha.10^{commit}"), eventName: "workflow_dispatch", actor: bot,
    ref: "refs/tags/v2-alpha.10", payload: { inputs: { version: "v2-alpha.10", batch_object: git("rev-parse", "v2-alpha.10") } }, ...overrides,
  } })
  state.observe = run => observedPublication({ github, context: { repo, payload: { workflow_run: run } } })
  return state
}

test("a quiet tree, non-engine pushes, early ticks and ticks queued before the work make no tag", async t => {
  const f = fixture(t)
  await f.tick(1)
  const old = f.merge(2, 1, "other")
  await f.tick(60)
  f.merge(3, 61)
  await f.tick(100)
  await f.tick(110, old)
  assert.deepEqual(f.calls, [])
  assert.deepEqual(f.issues, [])
  await f.tick(160, old)
  assert.match(f.issues[0].body, /predates the oldest/)
})

test("one PR that undoes its own engine edit does not restart installations", async t => {
  const f = fixture(t)
  const edit = f.merge(2, 0)
  const undo = f.merge(2, 0, "engine/fix", "1")
  f.prs.get(edit).merge_commit_sha = undo
  await f.tick(95)
  assert.deepEqual(f.calls, [])
  assert.deepEqual(f.issues, [])
})

test("merged_at drives one batch across a missed tick, a revert, multi-commit PR and unrelated main advance", async t => {
  const f = fixture(t)
  const first = f.merge(2, 0)
  const tip = f.merge(2, 0, "other")
  f.prs.get(first).merge_commit_sha = tip
  const revert = f.merge(3, 35, "engine/fix", "1")
  f.merge(4, 41, "other")
  await f.tick(39)
  assert.deepEqual(f.calls, [])
  await f.tick(69, revert)
  assert.equal(f.git("rev-parse", "v2-alpha.10^{commit}"), revert)
  assert.deepEqual(f.dispatches, [{ ...repo, workflow_id: "rust-v2-release.yml", ref: "v2-alpha.10",
    inputs: { version: "v2-alpha.10", batch_object: f.git("rev-parse", "v2-alpha.10") } }])
  await f.verify()
  await f.tick(75)
  assert.deepEqual(f.calls, ["refs/tags/v2-alpha.10"])
  assert.equal(f.dispatches.length, 1)
  const next = f.merge(5, 78)
  f.runs[0].status = "completed"
  f.runs[0].conclusion = "success"
  f.publish("v2-alpha.10", 101)
  await f.tick(103)
  assert.ok(f.output.some(s => s.includes(`#2 ${tip}`) && s.includes("6060s")))
  assert.ok(f.output.some(s => s.includes(`#3 ${revert}`) && s.includes("3960s")))
  assert.ok(!f.output.some(s => s.includes(`#5 ${next}`)))
  assert.deepEqual(f.issues, [])
  await assert.rejects(f.verify(), /already exists/)
  await f.tick(120)
  assert.equal(f.git("rev-parse", "v2-alpha.11^{commit}"), next)
  assert.equal(f.dispatches.length, 2)
  await assert.rejects(f.verify(), /refs changed/)
})

test("recovers an orphan receipt but not an uncertain response with an observable run", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  f.beforeDispatch = true
  await assert.rejects(f.tick(42), /lost before/)
  assert.match(f.issues[0].body, /no publisher run observed/)
  f.beforeDispatch = false
  f.afterDispatch = true
  await assert.rejects(f.tick(92), /lost response/)
  await f.tick(107)
  assert.equal(f.dispatches.length, 1)
  assert.deepEqual(f.calls, ["refs/tags/v2-alpha.10"])
  assert.equal(f.issues.length, 1)
})

test("an overlapping writer cannot take a reserved version; a manual tag is never adopted", async t => {
  const f = fixture(t)
  const target = f.merge(2, 0)
  f.race = tag => f.git("tag", tag, target)
  await assert.rejects(f.tick(50), /ref already exists/)
  await assert.rejects(f.tick(65), /Not an annotated batch/)
  assert.equal(f.git("rev-parse", "v2-alpha.10"), target)
  assert.deepEqual(f.dispatches, [])
  assert.equal(f.issues.length, 1)
})

test("only one of two concurrent reservations can dispatch", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  const result = await Promise.allSettled([f.tick(41), f.tick(42)])
  assert.equal(result.filter(r => r.status === "fulfilled").length, 1)
  assert.equal(f.dispatches.length, 1)
  assert.equal(f.calls.length, 1)
})

test("a stalled, failed, then rerun gate keeps the evidence for all waiting merges in one open issue", async t => {
  const f = fixture(t)
  const first = f.merge(2, 0)
  await f.tick(41)
  await f.tick(91)
  const issue = f.issues[0]
  assert.match(issue.body, /Publication lag, not a passed check/)
  const second = f.merge(3, 95)
  f.jobs.push({ name: "build (aarch64-apple-darwin)", conclusion: "failure",
    steps: [{ name: "Sign", conclusion: "success" }, { name: "Lived-in release gate (strict)", conclusion: "failure" }] })
  const run = f.runs[0]
  Object.assign(run, { status: "completed", conclusion: "failure" })
  await f.tick(106)
  const body = issue.body
  await f.tick(119)
  assert.equal(issue.body, body)
  assert.ok(body.includes("aarch64-apple-darwin) / Lived-in release gate (strict)"))
  assert.ok(body.includes(first) && body.includes(second) && body.includes(run.html_url))
  assert.equal(f.failed.length, 2)
  Object.assign(run, { status: "in_progress", conclusion: null, run_attempt: 2 })
  await f.tick(136)
  assert.equal(f.issues.length, 1)
  assert.equal(issue.state, "open")
  assert.equal(f.dispatches.length, 1)
  Object.assign(run, { status: "completed", conclusion: "success" })
  f.publish("v2-alpha.10", 145)
  await f.tick(150)
  assert.equal(f.dispatches[1].ref, "v2-alpha.11")
  assert.ok(f.output.some(s => s.includes("Missed two hours") && s.includes("8700s")))
})

test("a tag or green run is not delivery, nor is a draft, a partial upload or an absent timestamp", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  await f.tick(100)
  Object.assign(f.runs[0], { status: "completed", conclusion: "success" })
  await assert.rejects(f.tick(110), /no complete published/)
  for (const change of [r => { r.draft = true }, r => { r.assets.pop() }, r => { r.assets[0].size = 0 },
    r => { r.published_at = null }, r => { r.assets[1].state = "new" }]) {
    change(f.publish("v2-alpha.10", 112))
    await assert.rejects(f.tick(120), /no complete published/)
  }
  assert.equal(f.dispatches.length, 1)
  assert.equal(f.issues.length, 1)
})

test("an older omitted merge is pending despite a more recently published version, and a moved ref isn't proof", async t => {
  const f = fixture(t)
  const a = f.merge(2, 0)
  f.git("tag", "v2-alpha.10", a)
  f.run("v2-alpha.10", "success", "owner")
  const b = f.merge(3, 10)
  f.publish("v2-alpha.10", 51)
  await f.tick(52)
  assert.equal(f.git("rev-parse", "v2-alpha.11^{commit}"), b)
  f.publish("v2-alpha.11", 60)
  f.runs[0].head_sha = a
  await assert.rejects(f.tick(70), /Missing successful release run/)
  assert.ok(f.issues[0].body.includes(b))
})

test("a successful dry run isn't publication and a failed rerun doesn't undo a prior publish step", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  f.runs[0].published = "skipped"
  await assert.rejects(f.tick(44), /Missing successful release run/)
  Object.assign(f.runs[0], { published: "success", conclusion: "failure", run_attempt: 2 })
  f.live = []
  await assert.rejects(f.tick(55), /refs changed/)
  f.live = [{ ref: "refs/tags/v2-alpha.9", object: { sha: "moved" } }]
  await assert.rejects(f.tick(65), /tag moved/)
  assert.deepEqual(f.calls, [])
  f.live = null
  await f.tick(70)
  assert.equal(f.dispatches.length, 1)
})

test("cancellation without jobs and an orphan draft stay held with a diagnosis", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  await f.tick(50)
  Object.assign(f.runs[0], { status: "completed", conclusion: "cancelled", attempts: { 1: [] } })
  await f.tick(60)
  assert.match(f.issues[0].body, /cancelled: no completed publication check/)
  f.runs.shift()
  f.publish("v2-alpha.10", 65).draft = true
  await assert.rejects(f.tick(75), /no complete published/)
  assert.equal(f.dispatches.length, 1)
})

test("an exact push publication can notify the observer; losing the predecessor still preserves a failed job", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  f.git("tag", "v2-alpha.10")
  const run = f.run("v2-alpha.10", "success", "owner")
  f.publish("v2-alpha.10", 20)
  assert.equal(await f.observe(run), true)
  f.releases.clear()
  run.conclusion = "failure"
  await assert.rejects(f.tick(50), /No published predecessor/)
  assert.match(f.issues[0].body, /checksums, provenance & release/)
})

test("missing or off-main baselines and a tag that moves backwards cannot advance coverage", async t => {
  const f = fixture(t)
  f.releases.clear()
  await assert.rejects(f.tick(1), /No published predecessor/)
  f.publish("v2-alpha.9", -60)
  f.git("checkout", "-qb", "side")
  const side = f.merge(2, 0)
  f.git("checkout", "-q", "main")
  f.git("tag", "v2-alpha.10", side)
  f.publish("v2-alpha.10", 10)
  await assert.rejects(f.tick(50), /not a forward release/)
  f.git("tag", "v2-alpha.11", f.base)
  await assert.rejects(f.tick(60), /predecessor is not on main/)
  assert.equal(f.calls.length, 0)
})

test("an input, a bot name or an untrusted or changed receipt cannot authorize a release", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  await f.tick(44)
  for (const change of [{ actor: "someone" }, { ref: "refs/heads/v2-alpha.10" }, { eventName: "push" },
    { payload: { inputs: { version: "v2-alpha.11" } } }, { ref: "refs/tags/v2-beta.1" }]) {
    await assert.rejects(f.verify(change), /Not an automatic/)
  }
  await assert.rejects(f.verify({ sha: f.base }), /changed tag target/)
  const origin = f.origins.get(101)
  for (const change of [{ event: "pull_request" }, { path: "other.yml" }, { head_branch: "other" },
    { head_sha: f.base }, { head_repository: { full_name: "other/repo" } }, { repository: { full_name: "other/repo" } }]) {
    f.origins.set(101, { ...origin, ...change })
    await assert.rejects(f.verify(), /Not a scheduled main/)
  }
  f.origins.set(101, origin)
  f.protected = false
  await assert.rejects(f.verify(), /protected main/)
  await assert.rejects(f.tick(50), /protected main/)
})

test("a denied read, changed channel or missing merge evidence holds instead of guessing", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  f.readError = Object.assign(Error("forbidden"), { status: 403 })
  await assert.rejects(f.tick(45), /forbidden/)
  f.readError = null
  f.prs.clear()
  await assert.rejects(f.tick(60), /merge time/)
  f.git("tag", "v2-beta.1")
  await assert.rejects(f.tick(75), /changed v2 alpha channel/)
  assert.deepEqual(f.calls, [])
})

test("a schedule at the right SHA without this exact reservation cannot authorize or recover a tag", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  f.beforeDispatch = true
  await assert.rejects(f.tick(45), /lost before/)
  const [original] = f.artifacts.get(101) ?? [{}]
  for (const replacement of [[], [{ ...original, expired: true }], [{ ...original, name: "v2-reservation-other" }],
    [{ ...original, workflow_run: { id: 101, head_sha: f.base } }]]) {
    f.artifacts.set(101, replacement)
    await assert.rejects(f.verify(), /reservation/)
  }
  f.beforeDispatch = false
  await assert.rejects(f.tick(60), /reservation/)
  assert.equal(f.dispatches.length, 0)
  f.artifacts.set(101, [original])
  await assert.rejects(f.verify({ payload: { inputs: { version: "v2-alpha.10", batch_object: f.base } } }), /object/)
  const steps = scheduler.jobs.batch.steps
  const upload = steps.findIndex(s => s.uses?.startsWith("actions/upload-artifact@"))
  assert.ok(upload > 0 && steps[upload + 1].with.script.includes(".reserve("))
  assert.match(steps[upload].with.name, /reservation/)
})

test("a no-op schedule cannot be used as a receipt for an unrelated tag", async t => {
  const f = fixture(t)
  await f.tick(1)
  const tag = "v2-alpha.10"
  const message = "Automatic v2 batch from run 101"
  f.git("tag", "-a", tag, "-m", message)
  f.receipts.set(f.git("rev-parse", tag), { tag, message, object: { type: "commit", sha: f.base } })
  await assert.rejects(f.tick(65), /no uncovered engine merge/i)
  assert.deepEqual(f.dispatches, [])
})

test("a missing admission artifact leaves no visible tag and names the affected merge", async t => {
  const f = fixture(t)
  const sha = f.merge(2, 0)
  f.uploadFailed = true
  await assert.rejects(f.tick(41), /reservation/)
  assert.deepEqual(f.calls, [])
  assert.deepEqual(f.dispatches, [])
  assert.ok(f.issues[0].body.includes(sha))
  assert.match(f.issues[0].body, /reservation/i)
})

test("one unreadable attempt does not discard another attempt's failure or a newer waiting merge", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  await f.tick(41)
  const later = f.merge(3, 50)
  Object.assign(f.runs[0], { run_attempt: 2, missingAttempt: 2,
    attempts: { 1: [{ name: "build (Mac)", conclusion: "failure", steps: [{ name: "Sign", conclusion: "failure" }] }] } })
  await assert.rejects(f.tick(57), /attempt 2.*503/)
  const issue = f.issues[0]
  assert.match(issue.body, /attempts\/1.*build \(Mac\) \/ Sign/)
  assert.ok(issue.body.includes(later))
  assert.match(issue.body, /attempt 2.*503/)
})

test("a bot dry run cannot block recovery or start downstream verification; only this exact published attempt counts", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  f.beforeDispatch = true
  await assert.rejects(f.tick(41), /lost before/)
  const dry = f.run("v2-alpha.10", "success")
  dry.published = "skipped"
  f.beforeDispatch = false
  await f.tick(60)
  assert.equal(f.dispatches.length, 1)
  const real = f.runs[0]
  Object.assign(real, { status: "completed", conclusion: "success" })
  assert.equal(await f.observe(real), false)
  const data = f.publish("v2-alpha.10", 75)
  assert.equal(await f.observe(dry), false)
  assert.equal(await f.observe(real), true)
  real.published = "skipped"
  assert.equal(await f.observe(real), false)
  real.published = "success"
  assert.equal(await f.observe({ ...real, head_sha: f.base }), false)
  data.assets.pop()
  assert.equal(await f.observe(real), false)
  assert.match(workflow("see-it-working").jobs.list.if, /needs\.published\.outputs/)
})

test("a complete predecessor moved to an unpublished commit cannot hide an affected merge", async t => {
  const f = fixture(t)
  const first = f.merge(2, 0)
  f.git("tag", "v2-alpha.10", first)
  f.run("v2-alpha.10", "success", "owner")
  f.publish("v2-alpha.10", 20)
  const hidden = f.merge(3, 26)
  f.merge(4, 35)
  await f.tick(75)
  f.git("update-ref", "refs/tags/v2-alpha.10", hidden, first)
  Object.assign(f.runs[0], { status: "completed", conclusion: "failure" })
  f.jobs = [{ name: "build (macOS)", conclusion: "failure", steps: [{ name: "Sign", conclusion: "failure" }] }]
  await assert.rejects(f.tick(85), /predecessor/)
  assert.ok(f.issues[0].body.includes(hidden))
  assert.match(f.issues[0].body, /build \(macOS\) \/ Sign/)
})

test("a missed tick spanning a failed attempt and late success keeps both the failed gate and deadline", async t => {
  const f = fixture(t)
  const sha = f.merge(2, 0)
  await f.tick(45)
  const run = f.runs[0]
  Object.assign(run, { status: "completed", conclusion: "success", run_attempt: 2,
    attempts: { 1: [{ name: "build (linux)", conclusion: "failure", steps: [{ name: "Strict", conclusion: "failure" }] }] } })
  f.publish("v2-alpha.10", 128)
  await f.tick(140)
  assert.ok(f.failed.some(s => s.includes("deadline")))
  const body = f.issues[0].body
  assert.match(body, /attempts\/1.*build \(linux\) \/ Strict/)
  assert.match(body, /deadline.*7680s/i)
  assert.ok(body.includes(sha))
  await f.tick(155)
  assert.equal(f.issues[0].body, body)
  f.issues[0].state = "closed"
  await f.tick(170)
  assert.equal(f.issues.length, 1)
  assert.equal(f.failed.length, 1)
})

test("an overdue running build fails the deadline and records the actual queued job without inventing a failed gate", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  await f.tick(45)
  f.jobs = [{ name: "build (Intel Mac)", status: "queued", conclusion: null, steps: [] }]
  await f.tick(121)
  assert.ok(f.failed.some(s => s.includes("deadline")))
  assert.match(f.issues[0].body, /build \(Intel Mac\).*queued/)
  assert.match(f.issues[0].body, /deadline/i)
  assert.doesNotMatch(f.issues[0].body, /build \(Intel Mac\) failed/)
})

test("one missing association preserves known and unresolved commits plus the publisher failure", async t => {
  const f = fixture(t)
  const known = f.merge(2, 0)
  await f.tick(45)
  const missing = f.merge(3, 50)
  const later = f.merge(4, 52)
  f.prs.delete(missing)
  Object.assign(f.runs[0], { status: "completed", conclusion: "failure" })
  f.jobs = [{ name: "container (arm64)", conclusion: "failure", steps: [{ name: "Build", conclusion: "failure" }] }]
  await assert.rejects(f.tick(60), /merge time/)
  const body = f.issues[0].body
  for (const sha of [known, missing, later]) assert.ok(body.includes(sha))
  assert.match(body, /container \(arm64\) \/ Build/)
  assert.match(body, /merge time/)
  f.prs.set(missing, { number: 3, merged_at: time(50), merge_commit_sha: missing, base: { ref: "main", repo: source } })
  f.denied = { sha: later, error: Object.assign(Error("denied"), { status: 403 }) }
  await assert.rejects(f.tick(65), /Cannot read PR.*403/)
  f.denied = { sha: later, error: Error("disconnected") }
  await assert.rejects(f.tick(70), /Cannot read PR.*API error/)
  f.denied = null
  await f.tick(75)
  assert.ok(f.issues[0].body.includes(`#3 \`${missing}\``))
})

test("stale admission, delayed reservation and dispatch failure share one open incident", async t => {
  const f = fixture(t)
  const merge = f.merge(2, 0)
  await f.tick(91, f.base)
  f.beforeDispatch = true
  await assert.rejects(f.tick(106), /lost before/)
  assert.equal(f.issues.length, 1)
  assert.ok(f.issues[0].body.includes(merge))
  assert.match(f.issues[0].body, /predates the oldest/)
  assert.match(f.issues[0].body, /dispatch the publisher/)
})

test("jobless failure on a previous attempt remains linked with publisher timing after late success", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  await f.tick(41)
  Object.assign(f.runs[0], { status: "completed", conclusion: "success", run_attempt: 2,
    attempts: { 1: [] }, conclusions: { 1: "cancelled" } })
  f.publish("v2-alpha.10", 135)
  await f.tick(147)
  const body = f.issues[0].body
  assert.match(body, /attempts\/1.*cancelled: no completed/)
  assert.match(body, /attempts\/2.*12:41:00/)
  assert.ok(body.includes(time(135)))
  f.runs[0].missingConclusion = true
  await assert.rejects(f.tick(150), /attempt 1 conclusion \(403\)/)
  assert.ok(f.issues[0].body.includes(body))
})

test("a late publication keeps its own attempt link when the next batch is also overdue", async t => {
  const f = fixture(t)
  const released = f.merge(2, 0)
  await f.tick(41)
  const publisher = f.runs[0]
  const waiting = f.merge(3, 60)
  Object.assign(publisher, { status: "completed", conclusion: "success" })
  f.publish("v2-alpha.10", 200)
  await f.tick(210)
  const body = f.issues[0].body
  assert.ok(body.includes(`${publisher.html_url}/attempts/1`))
  assert.ok(body.includes(released) && body.includes(waiting))
  assert.match(body, /No publisher yet for the outstanding merges/)
  assert.equal(f.dispatches[1].ref, "v2-alpha.11")
})

test("replaced uploads cannot inherit a prior publication time or become a trusted baseline", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  await f.tick(45)
  Object.assign(f.runs[0], { status: "completed", conclusion: "success", uploaded: time(160) })
  const replaced = f.publish("v2-alpha.10", 160)
  replaced.published_at = time(-20)
  await assert.rejects(f.tick(170), /publication time/)
  assert.equal(await f.observe(f.runs[0]), false)
  f.merge(3, 171)
  f.git("tag", "v2-alpha.11")
  f.run("v2-alpha.11", "success", "owner")
  f.publish("v2-alpha.11", 180)
  await assert.rejects(f.tick(181), /predecessor/)
  assert.equal(f.calls.length, 1)
  assert.doesNotMatch(release.jobs.release.steps.at(-1).run, /--clobber/)
})

test("negative publication intervals fail admission even if jobs and assets agree", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  await f.tick(42)
  Object.assign(f.runs[0], { status: "completed", conclusion: "success" })
  f.publish("v2-alpha.10", -1)
  await assert.rejects(f.tick(60), /predates merge/)
})

test("unreadable predecessor does not hide a failed publisher or the unresolved affected merge", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  f.git("tag", "v2-alpha.10")
  f.run("v2-alpha.10", "success", "owner")
  f.publish("v2-alpha.10", 12)
  const affected = f.merge(3, 20)
  await f.tick(62)
  f.readError = Object.assign(Error("denied"), { status: 403, tag: "v2-alpha.10" })
  Object.assign(f.runs[0], { status: "completed", conclusion: "failure" })
  f.jobs.push({ name: "build (linux)", conclusion: "failure", steps: [{ name: "Strict", conclusion: "failure" }] })
  await assert.rejects(f.tick(75), /predecessor.*403/)
  assert.match(f.issues[0].body, /build \(linux\) \/ Strict/)
  assert.ok(f.issues[0].body.includes(affected))
})

test("a full incident spills only new facts into comments and never blocks dispatch", async t => {
  const f = fixture(t)
  const first = f.merge(2, 0)
  await f.tick(95, f.base)
  const body = f.issues[0].body
  f.issues[0].body = body.padEnd(65535, " ")
  const second = f.merge(3, 6)
  await f.tick(121)
  await f.tick(127)
  await f.tick(142)
  assert.equal(f.dispatches.length, 1)
  assert.equal(f.issues[0].body.length, 65535)
  const more = f.comments.map(c => c.body).join("\n")
  assert.equal(more.split(first).length, 1)
  assert.equal(more.split(second).length, 2)
  assert.equal(more.split("#2 not published").length, 2)
  assert.ok(more.includes("#3 not published"))
})

test("a large first incident preserves all queued checks across bounded comment pages", async t => {
  const f = fixture(t)
  f.merge(2, 0)
  await f.tick(42)
  f.jobs = Array.from({ length: 800 }, (_, i) => ({ name: `job ${i} ${"z".repeat(80)}`, status: "queued", conclusion: null }))
  await f.tick(125)
  assert.equal(f.issues.length, 1)
  assert.ok(f.comments.length >= 2)
  assert.ok(f.comments.every(c => c.body.length <= 65536 && c.issue_number === 1))
  assert.ok(f.comments.at(-1).body.includes("job 799 "))
})

test("the real workflow resolves only verified batches and tag pushes to the existing gated publisher", t => {
  const { jobs } = workflow("rust-v2-batches")
  assert.equal(jobs.batch.concurrency["cancel-in-progress"], false)
  assert.match(jobs.batch.if, /event_name == 'schedule'/)
  const resolve = release.jobs["resolve-version"].steps
  assert.equal(resolve[0].if, resolve[1].if)
  assert.match(resolve[1].with.script, /\.authorize\(/)
  assert.match(resolve[2].env.VERIFIED_BATCH, /steps\.batch\.outcome == 'success'/)
  const directory = mkdtempSync(join(process.cwd(), ".v2-resolve-"))
  const output = join(directory, "output")
  t.after(() => rmSync(directory, { recursive: true }))
  for (const [event, verified, expected] of [["workflow_dispatch", "false", "false"], ["workflow_dispatch", "true", "true"], ["push", "false", "true"]]) {
    writeFileSync(output, "")
    execFileSync("bash", ["-eo", "pipefail", "-c", resolve[2].run], { env: {
      GITHUB_EVENT_NAME: event, VERIFIED_BATCH: verified, GITHUB_REF_NAME: "v2-alpha.10",
      INPUT_VERSION: "v2-alpha.10", GITHUB_OUTPUT: output,
    } })
    assert.equal(readFileSync(output, "utf8"), `version=v2-alpha.10\nis_tag=${expected}\n`)
  }
  assert.equal(builds.strategy.matrix.include.length, 5)
  assert.deepEqual(builds.strategy.matrix.include.filter(b => b.lived_in).map(b => b.target),
    ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"])
  assert.deepEqual(release.jobs["build-container"].strategy.matrix.include.map(b => b.arch), ["amd64", "arm64"])
  assert.deepEqual(release.jobs.release.needs, ["resolve-version", "build-binaries", "build-container"])
  assert.deepEqual(release.jobs.release.steps.at(-3), resolve[1])
  const [attest, publish] = release.jobs.release.steps.slice(-2)
  assert.match(attest.uses, /attest-build-provenance/)
  assert.equal(attest.if, publish.if)
  assert.match(publish.run, /--verify-tag/)
  assert.match(publish.run, /FETCH_HEAD\^\{commit\}/)
  assert.match(workflow("see-it-working").jobs.published.if, /workflow_run\.event == 'workflow_dispatch'/)
})

test("the publish shell refuses a last-second tag move or object replacement and never clobbers an automatic release", () => {
  const script = release.jobs.release.steps.at(-1).run.replaceAll("${{ runner.temp }}", "/unused")
  const run = (target, object = "reserved") => execFileSync("/bin/bash", ["-eo", "pipefail", "-c", `
    git() {
      case "$*" in
        "fetch --no-tags origin refs/tags/v2-alpha.10") ;;
        "rev-parse FETCH_HEAD^{commit}") echo "$TARGET";;
        "rev-parse FETCH_HEAD") echo "$OBJECT";;
        "rev-parse HEAD") echo pinned;;
        *) exit 2;;
      esac
    }
    gh() { echo "$*"; }
    ${script}`], { encoding: "utf8", env: { PATH: "/nonexistent", GITHUB_EVENT_NAME: "workflow_dispatch",
    GITHUB_SHA: "pinned", GITHUB_REF: "refs/tags/v2-alpha.10", TARGET: target, VERSION: "v2-alpha.10",
    BATCH_OBJECT: "reserved", OBJECT: object } })
  assert.throws(() => run("moved"), error => error.status === 1 && !error.stdout)
  assert.throws(() => run("pinned", "replaced"), error => error.status === 1 && !error.stdout)
  const command = run("pinned")
  assert.match(command, /^release create v2-alpha\.10 .*--verify-tag --prerelease/)
  assert.doesNotMatch(command, /clobber|upload/)
})
