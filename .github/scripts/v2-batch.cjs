const { execFileSync } = require("node:child_process")

const publisher = "rust-v2-release.yml"
const bot = "github-actions[bot]"
const channel = /^v2-alpha\.([1-9]\d*)$/
const minute = 60_000
// 40 min: Copilot 2026-12-25, group restarts while leaving two 15 min ticks and 50 min for
// publication (#3778, last 30 runs took at most 31m42s including queueing); derived, not an SLA.
const batchAge = 40 * minute
// 90 min: Copilot 2026-12-25, warn with two ticks left before #3778's two hours; derived.
const warnAge = 90 * minute
// 2 hours: Slugger 2026-12-25, #3778's merge-to-publication requirement; documented.
const deliveryWindow = 120 * minute

function complete(release) {
  if (!release || release.draft || !Number.isFinite(Date.parse(release.published_at))) return false
  const files = new Set(release.assets.filter(a => a.state === "uploaded" && a.size > 0).map(a => a.name))
  return files.has("SHA256SUMS.txt") && [
    "aarch64-apple-darwin.tar.gz", "x86_64-apple-darwin.tar.gz", "aarch64-unknown-linux-gnu.tar.gz",
    "x86_64-unknown-linux-gnu.tar.gz", "x86_64-pc-windows-msvc.zip",
  ].every(file => files.has(`ouro-v2-${release.tag_name}-${file}`))
}

async function releaseFor(github, repo, tag) {
  try {
    return (await github.rest.repos.getReleaseByTag({ ...repo, tag })).data
  } catch (error) {
    if (error.status === 404) return null
    throw error
  }
}

async function currentTag(github, repo, tag) {
  const { data: refs } = await github.rest.git.listMatchingRefs({ ...repo, ref: "tags/v2-" })
  const current = refs.find(r => r.ref === `refs/tags/${tag}`)
  if (!current || refs.some(r => {
    const match = channel.exec(r.ref.slice("refs/tags/".length))
    return !match || BigInt(match[1]) > BigInt(channel.exec(tag)[1])
  })) throw Error("Release refs changed during inspection")
  return current.object
}

// Only the trusted scheduling run can upload an artifact in its run namespace.
// Bind the exact annotated object BEFORE making the ref visible. Never download
// the artifact or take a run ID in a tag message as proof on its own.
const reservation = (tag, sha, object) => `v2-reservation-${tag}-${sha}-${object}`

async function checkReservation(github, repo, tag, sha, object) {
  const { data: receipt } = await github.rest.git.getTag({ ...repo, tag_sha: object })
  const match = /^Automatic v2 batch from run (\d+)$/.exec(receipt.message.trim())
  if (!match || receipt.tag !== tag || receipt.object.type !== "commit" || receipt.object.sha !== sha) {
    throw Error("Missing batch receipt or changed tag target")
  }
  const { data: run } = await github.rest.actions.getWorkflowRun({ ...repo, run_id: Number(match[1]) })
  const name = `${repo.owner}/${repo.repo}`
  if (name !== "ourostack/ouroboros" || run.repository.full_name !== name || run.head_repository.full_name !== name ||
      run.path !== ".github/workflows/rust-v2-batches.yml" || run.event !== "schedule" ||
      run.head_branch !== "main" || run.head_sha !== sha) throw Error("Not a scheduled main batch at this commit")
  const artifacts = await github.paginate(github.rest.actions.listWorkflowRunArtifacts,
    { ...repo, run_id: Number(match[1]), per_page: 100 })
  if (!artifacts.some(a => !a.expired && a.name === reservation(tag, sha, object) &&
      a.workflow_run?.id === Number(match[1]) && a.workflow_run.head_sha === sha)) {
    throw Error("No exact unexpired reservation in the scheduling run")
  }
  const { data: main } = await github.rest.repos.getBranch({ ...repo, branch: "main" })
  const { data: comparison } = await github.rest.repos.compareCommits({ ...repo, base: sha, head: main.commit.sha })
  if (!main.protected || comparison.merge_base_commit.sha !== sha) throw Error("Batch is not on protected main")
}

async function checkOrigin(github, repo, tag, sha, expected) {
  const object = await currentTag(github, repo, tag)
  if (object.type !== "tag") throw Error("Not an annotated batch tag")
  if (object.sha !== expected) throw Error("Reserved tag object changed")
  await checkReservation(github, repo, tag, sha, object.sha)
}

async function authorize({ github, context }) {
  const { repo, sha, ref, eventName, actor } = context
  const tag = ref.slice("refs/tags/".length)
  if (eventName !== "workflow_dispatch" || actor !== bot || !ref.startsWith("refs/tags/") ||
      !channel.test(tag) || context.payload.inputs.version !== tag) throw Error("Not an automatic v2 dispatch")
  await checkOrigin(github, repo, tag, sha, context.payload.inputs.batch_object)
  if (await releaseFor(github, repo, tag)) throw Error("Release already exists; refusing to overwrite it")
}

// Queue rebases can predate the merge by hours and the last commit in a PR need not touch
// engine/. Count the actual landed PR tips, not author dates, net diffs or release timestamps.
async function mergesSince(github, repo, git, base, head, unresolved) {
  const commits = git("rev-list", "--first-parent", "--reverse", `${base}..${head}`, "--", "engine/")
  const tips = []
  const seen = new Set()
  for (const sha of commits.split("\n").filter(Boolean)) {
    let prs
    try {
      prs = await github.paginate(github.rest.repos.listPullRequestsAssociatedWithCommit,
        { ...repo, commit_sha: sha, per_page: 100 })
    } catch (error) {
      unresolved.push(`Cannot read PR for ${sha} (${error.status ?? "API error"})`)
      continue
    }
    const pr = prs.find(p => Number.isFinite(Date.parse(p.merged_at)) && p.base.ref === "main" &&
      p.base.repo.full_name === `${repo.owner}/${repo.repo}` &&
      git("merge-base", sha, p.merge_commit_sha) === sha && git("merge-base", p.merge_commit_sha, head) === p.merge_commit_sha)
    if (!pr) {
      unresolved.push(`Cannot establish the merge time of ${sha}`)
      continue
    }
    if (seen.has(pr.merge_commit_sha)) continue
    seen.add(pr.merge_commit_sha)
    // Ignore a change undone inside one PR, not two distinct merges that cancel each other out.
    if (!git("diff-tree", "--name-only", "--no-renames", `${sha}^1`, pr.merge_commit_sha, "--", "engine/")) continue
    tips.push({ number: pr.number, sha: pr.merge_commit_sha, merged: pr.merged_at })
  }
  return tips.sort((a, b) => Date.parse(a.merged) - Date.parse(b.merged))
}

async function incident(github, repo, tag, reason, merges, link, historical = false) {
  const mark = "<!-- ouro-v2-batch -->"
  const issues = state => github.paginate(github.rest.issues.listForRepo, { ...repo, creator: bot, state, per_page: 100 })
  const owned = i => !i.pull_request && i.body?.startsWith(mark)
  let issue = (await issues("open")).find(owned)
  const facts = [...reason.split("\n").map(line => line.startsWith("Two-hour publication deadline") ? line : `**${tag}**: ${line}`),
    ...merges.map(m => `- #${m.number} \`${m.sha}\` merged ${m.merged}`)]
  const history = issue ? [issue] : historical ? (await issues("closed")).filter(owned) : []
  const recorded = new Set()
  for (const item of history) {
    const comments = await github.paginate(github.rest.issues.listComments, { ...repo, issue_number: item.number, per_page: 100 })
    for (const entry of [item, ...comments.filter(c => c.user.login === bot && owned(c))]) {
      for (const line of entry.body.split("\n")) recorded.add(line.trimEnd())
    }
  }
  const lines = facts.filter(line => !recorded.has(line))
  if (!lines.length) return false
  // 65536 chars: GitHub 2026-12-25, issue/comment body limit; documented. Spill new facts, not the whole history.
  const bodyLimit = 65536
  const prefix = `${mark}\nInspect the release run and repair the named check before retrying. Do not move the tag.`
  const addition = `\n\n[Batch check](${link})\n`
  const body = (issue?.body ?? prefix) + addition + lines.join("\n")
  if (!issue) {
    const { data } = await github.rest.issues.create({ ...repo, title: "v2 release blocked: engine merges awaiting publication",
      body: body.length <= bodyLimit ? body : prefix })
    if (body.length <= bodyLimit) return true
    issue = data
  } else if (body.length <= bodyLimit) {
    await github.rest.issues.update({ ...repo, issue_number: issue.number, body })
    return true
  }
  let page = mark + addition
  for (const line of lines) {
    if (page.length + line.length + 1 > bodyLimit) {
      await github.rest.issues.createComment({ ...repo, issue_number: issue.number, body: page })
      page = mark + addition
    }
    page += `${line}\n`
  }
  await github.rest.issues.createComment({ ...repo, issue_number: issue.number, body: page })
  return true
}

// A title correlates a queued dispatch with its reservation, not with successful delivery.
function publisherRun(run, tag, sha, object) {
  return run.head_branch === tag && run.head_sha === sha && (run.event === "push" ||
    (run.event === "workflow_dispatch" && run.actor.login === bot && run.display_title === `Publish ${tag} (${object})`))
}

function jobsFor(github, repo, run, attempt) {
  return github.paginate(github.rest.actions.listJobsForWorkflowRunAttempt,
    { ...repo, run_id: run.id, attempt_number: attempt, per_page: 100 })
}

function publishStep(jobs) {
  return jobs.find(j => j.name === "checksums, provenance & release")?.steps
    .find(s => s.name === "Publish GitHub Release (tag releases)" && s.conclusion === "success")
}

function delivered(step, release) {
  if (!step || !complete(release)) return false
  const start = Date.parse(step.started_at)
  const published = Date.parse(release.published_at)
  return start <= published && published <= Date.parse(step.completed_at) &&
    release.assets.every(a => start <= Date.parse(a.updated_at) && Date.parse(a.updated_at) <= published)
}

// The observer needs this exact attempt, not an earlier green attempt or a release
// with the same label. A manual dry run never triggers post-release verification.
async function observedPublication({ github, context }) {
  const { repo, payload: { workflow_run: run } } = context
  const tag = run.head_branch
  const { data: ref } = await github.rest.git.getRef({ ...repo, ref: `tags/${tag}` })
  const object = ref.object
  const target = object.type === "tag" ? (await github.rest.git.getTag({ ...repo, tag_sha: object.sha })).data.object : object
  return publisherRun(run, tag, target.sha, object.sha) &&
    delivered(publishStep(await jobsFor(github, repo, run, run.run_attempt)), await releaseFor(github, repo, tag))
}

// Read every attempt even if the failed run has since been retried or published.
async function inspect(github, repo, tag, target, object, release, unresolved) {
  const runs = (await github.paginate(github.rest.actions.listWorkflowRuns,
    { ...repo, workflow_id: publisher, head_sha: target, per_page: 100 })
  ).filter(r => publisherRun(r, tag, target, object))
  const result = { run: runs[0], published: false, failures: [], waiting: [], attempts: [] }
  for (const run of runs) {
    for (let attempt = 1; attempt <= run.run_attempt; attempt++) {
      const url = `[Release attempt ${attempt}](${run.html_url}/attempts/${attempt})`
      result.attempts.push(`${url} run created ${run.created_at}`)
      let jobs
      let conclusion = attempt === run.run_attempt ? run.conclusion : null
      try {
        jobs = await jobsFor(github, repo, run, attempt)
      } catch (error) {
        unresolved.push(`Cannot verify ${tag} run ${run.id} attempt ${attempt} (${error.status})`)
        jobs = []
      }
      const step = publishStep(jobs)
      if (step && complete(release)) {
        if (delivered(step, release)) result.published = true
        else unresolved.push(`Inconsistent publication time or replaced assets for ${tag} at ${target}`)
      }
      const checks = []
      for (const job of jobs) {
        if (!job.conclusion) result.waiting.push(`${job.name}: ${job.status}`)
        else if (!["success", "skipped"].includes(job.conclusion)) {
          checks.push([job.name, ...job.steps.filter(s => s.conclusion === "failure").map(s => s.name)].join(" / "))
        }
      }
      if (attempt < run.run_attempt && !checks.length && !step) {
        try {
          const { data } = await github.rest.actions.getWorkflowRunAttempt({ ...repo, run_id: run.id, attempt_number: attempt })
          conclusion = data.conclusion
        } catch (error) {
          unresolved.push(`Cannot read ${tag} run ${run.id} attempt ${attempt} conclusion (${error.status})`)
        }
      }
      const failed = conclusion && conclusion !== "success"
      if (checks.length || failed) {
        result.failures.push(`${url} ${failed ? conclusion : "failed checks"}: ${checks.join("; ") || "no completed publication check"}`)
      }
    }
  }
  return result
}

async function dispatch(github, repo, tag, sha, object, core) {
  await checkOrigin(github, repo, tag, sha, object)
  // GITHUB_TOKEN tag writes don't trigger push. Dispatch on the actual tag for provenance.
  await github.rest.actions.createWorkflowDispatch({
    ...repo, workflow_id: publisher, ref: tag, inputs: { version: tag, batch_object: object },
  })
  core.info(`Requested ${publisher} on ${tag}; not yet published`)
}

const runLink = context => `https://github.com/${context.repo.owner}/${context.repo.repo}/actions/runs/${context.runId}`

async function reserve({ github, context, core, plan }) {
  const { repo, sha } = context
  const { tag, object, merges } = plan
  let stage = `Verify the run-owned reservation for ${tag}`
  try {
    await checkReservation(github, repo, tag, sha, object)
    stage = `Reserve ${tag} on main without replacing another tag`
    const live = await currentTag(github, repo, plan.previous)
    if (live.sha !== plan.previousObject) throw Error("Published tag moved during inspection")
    await github.rest.git.createRef({ ...repo, ref: `refs/tags/${tag}`, sha: object })
    stage = `Verify ${tag} ownership and dispatch the publisher (no publisher run observed)`
    await dispatch(github, repo, tag, sha, object, core)
  } catch (error) {
    await incident(github, repo, tag, `${stage} failed`, merges, runLink(context))
    throw error
  }
}

async function batch({ github, context, core, now = Date.now(), cwd, deadline = message => core.setFailed(message) }) {
  const { repo, sha } = context
  const git = (...args) => execFileSync("git", args, { cwd, encoding: "utf8" }).trim()
  const contains = (tip, commit) => git("merge-base", tip, commit) === commit
  const commit = name => git("rev-parse", "--verify", `refs/tags/${name}^{commit}`)
  const object = name => git("rev-parse", `refs/tags/${name}`)
  const { git: refs, repos } = github.rest
  let tag = "batch"
  let merges = []
  const report = (reason, affected = merges, historical) => incident(github, repo, tag, reason, affected, runLink(context), historical)
  let stage = "Read protected main and the last published release"
  try {
    const { data: main } = await repos.getBranch({ ...repo, branch: "main" })
    const head = git("rev-parse", "HEAD")
    if (!main.protected || context.eventName !== "schedule" || context.ref !== "refs/heads/main" ||
        `${repo.owner}/${repo.repo}` !== "ourostack/ouroboros" || !contains(head, sha)) {
      throw Error("Expected the scheduled checkout of protected main")
    }
    const tags = git("tag", "--list", "v2-*", "--sort=-version:refname").split("\n")
    if (!tags.every(t => channel.test(t))) throw Error("Missing or changed v2 alpha channel")
    tag = tags[0]
    const latest = await releaseFor(github, repo, tag)
    const published = complete(latest)
    const target = commit(tag)
    const unresolved = []
    const evidence = await inspect(github, repo, tag, target, object(tag), latest, unresolved)
    const { run } = evidence
    let previous
    for (const name of tags.slice(1)) {
      try {
        const release = await releaseFor(github, repo, name)
        if (!complete(release)) continue
        const prior = commit(name)
        if (!contains(head, prior)) {
          unresolved.push(`Published predecessor is not on main: ${name}`)
          continue
        }
        if ((await inspect(github, repo, name, prior, object(name), release, unresolved)).published) {
          previous = prior
          break
        }
        unresolved.push(`Missing verified publication of predecessor ${name} at ${prior}`)
      } catch (error) {
        unresolved.push(`Cannot verify predecessor ${name} (${error.status})`)
      }
    }
    if (!previous && !published) {
      for (const failure of evidence.failures) await report(failure)
      stage = ["No published predecessor", ...unresolved].join("\n")
      throw Error(stage)
    }
    const base = previous ?? target
    stage = "Identify uncovered engine merges"
    merges = await mergesSince(github, repo, git, base, head, unresolved)
    const affected = published ? merges.filter(m => contains(target, m.sha)) : merges
    for (const failure of evidence.failures) await report(failure, affected, published && evidence.published)
    stage = "Verify tag ancestry on main and the publisher run for the exact commit"
    if (!contains(head, target) || !contains(target, base)) throw Error("Tag is not a forward release on main")
    const overdue = []
    if (published) {
      if (!evidence.published) {
        stage = ["Missing successful release run for the current tag target", ...unresolved].join("\n")
        throw Error(stage)
      }
      merges = merges.filter(m => {
        if (!contains(target, m.sha)) return true
        const elapsed = Date.parse(latest.published_at) - Date.parse(m.merged)
        if (elapsed < 0) {
          unresolved.push(`${tag} publication predates merge #${m.number} at ${m.sha}`)
          return true
        }
        const detail = `#${m.number} ${m.sha} merged ${m.merged} -> ${tag} ${target} published ${latest.published_at} (${elapsed / 1000}s)`
        if (elapsed > deliveryWindow) {
          overdue.push({ merge: m, detail })
          core.warning(`Missed two hours: ${detail}`)
        } else core.info(detail)
        return false
      })
      core.info(`${tag} published ${latest.published_at} at ${target}; ${merges.length} uncovered engine merges`)
    }
    const publishedLate = overdue.length > 0
    const age = merges.length ? now - Date.parse(merges[0].merged) : 0
    for (const merge of merges.filter(m => now - Date.parse(m.merged) >= deliveryWindow)) {
      overdue.push({ merge, detail: `#${merge.number} not published within two hours` })
    }
    if (overdue.length) {
      const historical = age < deliveryWindow
      const attempts = !published || publishedLate ? [...evidence.attempts] : []
      if (published && !historical) attempts.push("No publisher yet for the outstanding merges.")
      const blocker = evidence.waiting.length ? evidence.waiting : ["No queued job observed. Delay alone is not a failed release gate."]
      const reason = [...overdue.map(item => `Two-hour publication deadline missed: ${item.detail}`),
        ...attempts, ...blocker].join("\n")
      const recorded = await report(reason, overdue.map(item => item.merge), historical)
      if (!historical || recorded) deadline("Two-hour publication deadline missed; see the v2 release incident for evidence.")
    }
    if (unresolved.length) {
      stage = unresolved.join("\n")
      throw Error(stage)
    }
    if (published) {
      if (age < batchAge) return
      if (!contains(sha, merges[0].sha)) {
        if (age >= warnAge) await report("Publication lag: queued tick predates the oldest uncovered merge")
        return core.info("Tick predates the pending work; no stale tag")
      }
      tag = `v2-alpha.${BigInt(channel.exec(tag)[1]) + 1n}`
      stage = `Reserve ${tag} on main without replacing another tag`
      const { data: receipt } = await refs.createTag({
        ...repo, tag, message: `Automatic v2 batch from run ${context.runId}`, object: sha, type: "commit",
      })
      if (age >= warnAge) await report("Publication lag, not a passed check. No publisher observed yet.")
      return { tag, object: receipt.sha, merges, previous: tags[0], previousObject: object(tags[0]) }
    } else {
      stage = `Inspect ${tag} publication`
      if (run?.status === "completed" && run.conclusion !== "success") {
        return core.setFailed(`${tag}: release checks failed, see ${run.html_url}`)
      }
      if (run?.status === "completed" || (latest && !run)) {
        stage = `Verify ${tag} publication: missing release, draft or missing archives/checksums`
        throw Error("Tag has no complete published release with all five archives and checksums")
      }
      if (!run) await report("No matching publisher run after tag creation; checking the scheduled receipt before retrying dispatch.")
    }
    if (age >= warnAge) {
      await report(`Publication lag, not a passed check. ${!run ? "No publisher observed yet." : run.html_url}`)
    }
    if (run) return core.info(`${tag} still ${run.status}: ${run.html_url}`)
    stage = `Verify ${tag} ownership and dispatch the publisher (no publisher run observed)`
    if (!merges.some(m => contains(target, m.sha))) throw Error("No uncovered engine merge in reserved tag")
    await dispatch(github, repo, tag, target, object(tag), core)
  } catch (error) {
    await report(`${stage} failed`)
    throw error
  }
}

module.exports = { authorize, batch, observedPublication, reservation, reserve }
