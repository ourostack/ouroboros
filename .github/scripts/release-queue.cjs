const WORKFLOW = ".github/workflows/rust-v2-release.yml"
const GATE = "Lived-in release gate (strict)"
const TARGETS = new Set(["build (aarch64-apple-darwin)", "build (x86_64-unknown-linux-gnu)"])
const HOLDING = ["queued", "in_progress"]
const FAILED = new Set(["failure", "timed_out", "action_required", "startup_failure"])
const INPUT_FILES = new Set([
  "engine/Cargo.toml", "engine/Cargo.lock", "engine/rust-toolchain.toml", "engine/build-commit.rs",
  "engine/Dockerfile.v2", "engine/.dockerignore", "engine/tools/package-release.py",
  "engine/tools/Register-OuroStartup.ps1", WORKFLOW,
])
const PUBLISH = "checksums, provenance & release"
const GATE_DIR = "engine/tools/lived-in/"
// In the gate's folder, but the gate never reads them: Windows start-up is a check of its own.
const NOT_THE_GATE = /^engine\/tools\/lived-in\/(README\.md|windows_startup\.(py|ps1)|score_mixed_replies\.py|test_[^/]*\.py)$/
const INPUT_DIRS = ["engine/crates/", "engine/senses/", "engine/.cargo/", ".cargo/", GATE_DIR]
const releaseInputs = (files) => files.flatMap((file) => [file.filename, file.previous_filename])
  .filter((name) => !NOT_THE_GATE.test(name) && (INPUT_FILES.has(name) || INPUT_DIRS.some((dir) => name?.startsWith(dir))))
const changesGate = (files) => releaseInputs(files).some((name) => name.startsWith(GATE_DIR))
const gateFailed = (job) => TARGETS.has(job.name) &&
  job.steps?.some((step) => step.name === GATE && step.conclusion === "failure")

async function recoverReleaseQueue({ github, context, core }) {
  const repo = context.repo
  const fullName = `${repo.owner}/${repo.repo}`
  const skip = (reason) => {
    core.info(`Release queue unchanged: ${reason}`)
    return { outcome: "skipped", reason }
  }
  if (context.eventName !== "workflow_run" || context.payload.action !== "requested") {
    return skip("not a release request")
  }
  const id = context.payload.workflow_run.id
  const readRun = async (runId) => (await github.rest.actions.getWorkflowRun({ ...repo, run_id: runId })).data
  const incoming = await readRun(id)
  const workflow = (await github.rest.actions.getWorkflow({ ...repo, workflow_id: WORKFLOW })).data
  const mainRelease = (run) => run.workflow_id === workflow.id && run.path === WORKFLOW &&
    ["push", "workflow_dispatch"].includes(run.event) && run.head_branch === "main" &&
    run.repository?.full_name === fullName && run.head_repository?.full_name === fullName
  const eligible = (run) => mainRelease(run) && run.event === "push" && run.run_attempt === 1
  const waiting = (run) => eligible(run) && ["queued", "pending", "waiting"].includes(run.status)
  if (!waiting(incoming)) return skip("not an original waiting main release")

  const marked = (pr, sha) => pr.merged_at && pr.merge_commit_sha === sha &&
    pr.base.ref === "main" && pr.base.repo.full_name === fullName && pr.head.repo?.full_name === fullName &&
    pr.labels.some((label) => ["fixes-main", "fixes-the-queue"].includes(label.name))
  const listRuns = async (params) => github.paginate(github.rest.actions.listWorkflowRuns, {
    ...repo, workflow_id: workflow.id, branch: "main", per_page: 100, ...params,
  })
  // The run that holds the queue is "queued" while none of its jobs has a machine; one that waits
  // for the queue is "pending". Reading queued first can see a run twice, but never miss it.
  const holders = new Map()
  for (const status of HOLDING) {
    for (const run of await listRuns({ status, event: "push" })) {
      if (eligible(run) && run.id !== incoming.id) holders.set(run.id, run)
    }
  }
  const [older] = holders.values()
  if (holders.size !== 1 || older.id >= incoming.id) return skip("no single older main release holds the queue")
  const { data: failedPage } = await github.rest.actions.listWorkflowRuns({
    ...repo, workflow_id: workflow.id, event: "push", branch: "main", status: "failure", per_page: 1,
  })
  const failed = failedPage.workflow_runs[0]
  if (!failed || !eligible(failed) || failed.id >= older.id) return skip("no preceding failed main release")
  const jobs = (run) => github.paginate(github.rest.actions.listJobsForWorkflowRunAttempt, {
    ...repo, run_id: run.id, attempt_number: run.run_attempt, per_page: 100,
  })
  const failedJobs = await jobs(failed)
  const gateFailures = failedJobs.filter(gateFailed)
  if (!gateFailures.length || failedJobs.some((job) =>
    (FAILED.has(job.conclusion) && !gateFailures.includes(job)) ||
    job.steps?.some((step) => FAILED.has(step.conclusion) && step.name !== GATE))) {
    return skip("the earlier failure is not isolated to the strict release gate")
  }

  const compare = async (base, head) => {
    const { data } = await github.rest.repos.compareCommitsWithBasehead({
      ...repo, basehead: `${base}...${head}`, per_page: 100,
    })
    // GitHub returns at most 300 changed files, even when commits are paginated.
    // 2026-12-29, #5152's author: treat that documented boundary as incomplete evidence.
    if (!["ahead", "identical"].includes(data.status) || !Array.isArray(data.files) || data.files.length >= 300) return null
    return data
  }
  const oldChanges = await compare(failed.head_sha, older.head_sha)
  const newChanges = await compare(older.head_sha, incoming.head_sha)
  if (!oldChanges || !newChanges || !releaseInputs(newChanges.files).length) {
    return skip("ancestry is not established, or the fix changes no release inputs")
  }
  if ([oldChanges, newChanges].some(({ commits, total_commits: total }) => !Array.isArray(commits) || commits.length !== total)) {
    return skip("the commits containing the possible fix are incomplete")
  }
  // Filtered workflow-run searches stop at 1,000 (GitHub REST Actions docs).
  // Read unfiltered history and verify completeness instead of trusting a cap.
  const historyParams = { ...repo, workflow_id: workflow.id, per_page: 100 }
  const { data: history } = await github.rest.actions.listWorkflowRuns(historyParams)
  const completed = await github.paginate(github.rest.actions.listWorkflowRuns, historyParams)
  // A run that starts meanwhile pushes one already read onto the next page. That repeats a run,
  // it never hides one, so only a shortfall means something is missing.
  if (new Set(completed.map((run) => run.id)).size < history.total_count) return skip("release history is incomplete")
  const failedReleases = new Map(completed
    .filter((run) => mainRelease(run) && run.conclusion === "failure").map((run) => [String(run.id), run]))
  const passedGate = async (run, names) => (await jobs(run)).some((job) => names.has(job.name) &&
    job.steps?.some((step) => step.name === GATE && step.conclusion === "success"))
  // The linked failure must be the one that still holds things up: the gate hasn't passed since on
  // that system.
  const linksGateFailure = async (pr) => {
    const linked = new Set([...`${pr.body}`.matchAll(/\/actions\/runs\/(\d+)/g)].map(([, runId]) => failedReleases.get(runId)))
    linked.delete(undefined)
    for (const run of linked) {
      const names = new Set((await jobs(run)).filter(gateFailed).map((job) => job.name))
      const between = completed.filter((other) => mainRelease(other) && other.id > run.id && other.id < failed.id)
      for (const { name } of gateFailures.filter((job) => names.has(job.name))) {
        let open = true
        for (const later of between) open = open && !(await passedGate(later, new Set([name])))
        if (open) return true
      }
    }
    return false
  }
  // The labelled pull requests that change the release.
  const labelledIn = async (commits) => {
    const found = []
    for (const commit of commits) {
      const pulls = await github.paginate(github.rest.repos.listPullRequestsAssociatedWithCommit, {
        ...repo, commit_sha: commit.sha, per_page: 100,
      })
      const labelled = pulls.filter((pr) => marked(pr, commit.sha))
      if (labelled.length > 1) return null
      for (const { number } of labelled) {
        const { data: pr } = await github.rest.pulls.get({ ...repo, pull_number: number })
        const files = await github.paginate(github.rest.pulls.listFiles, { ...repo, pull_number: number, per_page: 100 })
        if (!marked(pr, commit.sha) || files.length !== pr.changed_files) return null
        const names = releaseInputs(files)
        if (names.length) found.push({ number, sha: commit.sha, names, pr, gate: changesGate(files) })
      }
    }
    return found
  }
  const labelled = await labelledIn(newChanges.commits)
  const olderLabelled = await labelledIn(oldChanges.commits)
  if (!labelled || !olderLabelled) return skip("a labelled pull request can't be read whole")
  // The labels say main or the queue is broken, not what broke it. To count as the fix for this gate,
  // a labelled pull request must change the gate itself or link the failure.
  const fixes = []
  for (const change of labelled) if (change.gate || await linksGateFailure(change.pr)) fixes.push(change)
  if (!fixes.length) return skip("no labelled fix for the gate between the predecessor and the waiting head")
  // Whatever a later commit calls itself, it may have taken a fix back if it changed the same file.
  const carried = new Set(releaseInputs(newChanges.files))
  for (const fix of fixes) {
    const since = await compare(fix.sha, incoming.head_sha)
    const changed = since && new Set(releaseInputs(since.files))
    if (!changed || fix.names.some((name) => changed.has(name) || !carried.has(name))) {
      return skip("a fix may have been taken back, at least in part")
    }
  }
  // The older release is expected to fail like the one before it: it changes neither the gate, the
  // workflow that runs it nor what a fix changes, and brings no labelled change to the release, for
  // whatever reason: only a fix has to prove it is about the gate, a possible cure doesn't. Nearly
  // every merge changes some other release input, so that alone doesn't count as a possible cure.
  const touched = new Set(releaseInputs(oldChanges.files))
  if (olderLabelled.length || changesGate(oldChanges.files) || touched.has(WORKFLOW) ||
    fixes.some((fix) => fix.names.some((name) => touched.has(name)))) {
    return skip("the predecessor may carry a cure of its own")
  }
  for (const run of completed.filter(mainRelease)) {
    // The latest attempt hides intermediate successes. Any rerun updated since
    // the reference failure is inconclusive, without inspecting just its last attempt.
    if (run.run_attempt !== 1) {
      const observed = Date.parse(run.updated_at)
      const reference = Date.parse(failed.updated_at)
      if (!Number.isFinite(observed) || !Number.isFinite(reference)) {
        return skip("the timing of a previous rerun is unknown")
      }
      if (observed >= reference) return skip("a later rerun makes the historical gate failure inconclusive")
      continue
    }
    if (run.status !== "completed" || run.id <= failed.id) continue
    if (await passedGate(run, new Set(gateFailures.map((job) => job.name)))) {
      return skip("a later release passed the gate that failed")
    }
  }
  // GitHub lists the publishing job only once every build is done, the gate's among them.
  const canStop = async () => {
    const current = await readRun(older.id)
    if (!eligible(current) || !HOLDING.includes(current.status) || current.head_sha !== older.head_sha) return false
    const currentJobs = await jobs(current)
    if (!currentJobs.length || currentJobs.some((job) =>
      job.name === PUBLISH ||
      (gateFailures.some((failedJob) => failedJob.name === job.name) &&
        (job.conclusion === "success" || job.steps?.some((step) => step.name === GATE && step.conclusion === "success"))))) return false
    return true
  }
  for (const { number, sha } of fixes) {
    const { data: current } = await github.rest.pulls.get({ ...repo, pull_number: number })
    if (!marked(current, sha)) return skip("a fix lost its label during inspection")
  }
  const currentFailure = await readRun(failed.id)
  if (!eligible(currentFailure) ||
    currentFailure.status !== "completed" || currentFailure.conclusion !== "failure" ||
    !waiting(await readRun(id)) || !await canStop()) {
    return skip("the predecessor, gate, or publication phase changed during inspection")
  }
  // The gate hadn't passed a moment ago. Before anything is published it must pass, its build must
  // end, and the publishing job must get a machine and fetch every archive, so this comes first.
  await github.rest.actions.cancelWorkflowRun({ ...repo, run_id: older.id })
  core.info(`Release queue recovery requested: stop pre-publication run ${older.id} for gate-fix run ${id}`)
  return { outcome: "cancel-requested", runId: older.id, fixRunId: id }
}

module.exports = { recoverReleaseQueue }
