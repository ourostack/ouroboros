import { spawnSync } from "node:child_process"
import { isDeepStrictEqual } from "node:util"
import { pathToFileURL } from "node:url"

const repo = "ourostack/ouroboros"
const main = `repos/${repo}/branches/main`
const sha = /^[0-9a-f]{40}$/
const positive = (n: number) => Number.isSafeInteger(n) && n > 0

type Page<T> = { totalCount: number; nodes: T[] }
const complete = <T,>(page: Page<T>) => Array.isArray(page.nodes) && page.nodes.length === page.totalCount
type Rule = { context: string; integration_id: number }
type Check = {
  __typename: string; name: string; databaseId: number; status: string; conclusion: string
  checkSuite: { workflowRun: { event: string } }
}
type Runs = {
  total_count: number
  check_runs: { name: string; id: number; head_sha: string; app: { id: number }; status: string; conclusion: string }[]
}
type Rollup = { state: string; contexts: Page<Check> }
type Pull = {
  number: number; state: string; isDraft: boolean; baseRefName: string; headRefName: string; headRefOid: string
  headRepository: { nameWithOwner: string }; author: { login: string }; reviewDecision: string | null; mergeable: string
  isInMergeQueue: boolean; mergeQueueEntry: { position: number } | null; autoMergeRequest: { enabledAt: string } | null
  files: Page<{ path: string; changeType: string }>; comments: { totalCount: number }; labels: Page<{ name: string }>
  closingIssuesReferences: Page<{ number: number; state: string; repository: { nameWithOwner: string } }>
  commits: Page<{ commit: { oid: string; authors: { totalCount: number }; parents: { totalCount: number }; statusCheckRollup: Rollup } }>
}

// One bounded GitHub page per connection. An incomplete page blocks the pilot.
const query = `query($number:Int!) {
  repository(owner:"ourostack", name:"ouroboros") {
    defaultBranchRef { name target { oid } }
    pullRequest(number:$number) {
      number state isDraft baseRefName headRefName headRefOid headRepository { nameWithOwner } author { login }
      reviewDecision mergeable isInMergeQueue mergeQueueEntry { position } autoMergeRequest { enabledAt }
      files(first:100) { totalCount nodes { path changeType } }
      labels(first:100) { totalCount nodes { name } }
      comments(first:1) { totalCount }
      closingIssuesReferences(first:100) { totalCount nodes { number state repository { nameWithOwner } } }
      commits(last:1) { totalCount nodes { commit {
        oid authors(first:1) { totalCount } parents(first:1) { totalCount }
        statusCheckRollup { state contexts(first:100) { totalCount nodes {
          __typename ... on CheckRun { name databaseId status conclusion checkSuite { workflowRun { event } } }
        } } }
      } } }
    }
  }
}`

export type Read = (args: string[]) => string

function protections(read: Read) {
  const branch = JSON.parse(read(["api", main]))
  const classic = branch.protection.required_status_checks
  const pages: { type: string; parameters: { merge_method: string; grouping_strategy: string; required_status_checks: Rule[] } }[][] =
    JSON.parse(read(["api", `repos/${repo}/rules/branches/main`, "--paginate", "--slurp"]))
  if (!pages.every(Array.isArray)) throw new Error("Incomplete GitHub rules response; require every page.")
  const rules = pages.flat()
  const queue = rules.filter(r => r.type === "merge_queue")
  const required = rules.filter(r => r.type === "required_status_checks").flatMap(r => r.parameters.required_status_checks)
  if (branch.protected !== true || !sha.test(branch.commit.sha) || classic.checks.length || classic.contexts.length ||
      queue.length !== 1 || queue[0].parameters.merge_method !== "REBASE" || queue[0].parameters.grouping_strategy !== "ALLGREEN" ||
      !required.length || required.some(r => !r.context || !positive(r.integration_id))) {
    throw new Error("Cannot verify main's REBASE, ALLGREEN and app-bound check rules; inspect branch protection.")
  }
  return { base: String(branch.commit.sha), required }
}

// GraphQL knows the workflow event; REST exposes the app ID even when CheckSuite.app is not readable.
function passed(head: string, rollup: Rollup, runs: Runs, required: Rule[], event: "pull_request" | "merge_group") {
  if (rollup?.state !== "SUCCESS" || !complete(rollup.contexts) || runs.check_runs.length !== runs.total_count) return false
  return required.every(rule => {
    const matches = rollup.contexts.nodes.filter(c => c.__typename === "CheckRun" && c.name === rule.context)
    const check = matches[0]
    return matches.length === 1 && positive(check.databaseId) && check.status === "COMPLETED" && check.conclusion === "SUCCESS" &&
      check.checkSuite.workflowRun.event === event && runs.check_runs.some(run =>
        run.id === check.databaseId && run.head_sha === head && run.name === rule.context && run.app.id === rule.integration_id &&
        run.status === "completed" && run.conclusion === "success")
  })
}

function inspectOne(read: Read, rules: ReturnType<typeof protections>, { number, head }: { number: number; head: string }) {
  const reply = JSON.parse(read(["api", "graphql", "-f", `query=${query}`, "-F", `number=${number}`]))
  const { defaultBranchRef, pullRequest: p }: { defaultBranchRef: { name: string; target: { oid: string } }; pullRequest: Pull } = reply.data.repository
  if (reply.errors || defaultBranchRef.name !== "main" || defaultBranchRef.target.oid !== rules.base || p.number !== number) {
    throw new Error("Could not read an intact snapshot on main; repeat the inspection.")
  }
  const problems: string[] = []
  const commit = p.commits.nodes[0].commit
  if (p.headRefOid !== head || commit.oid !== head) problems.push("head changed; select again")
  if (p.state !== "OPEN" || p.isDraft !== false || p.baseRefName !== "main" || p.headRepository.nameWithOwner !== repo ||
      !p.author.login || ![null, "APPROVED"].includes(p.reviewDecision) || !complete(p.labels) ||
      p.labels.nodes.some(l => l.name === "probe") || p.headRefName.startsWith("probe/")) problems.push("not an open reviewed main candidate")
  if (p.mergeable !== "MERGEABLE") problems.push("not known mergeable")
  if (p.commits.totalCount !== 1 || commit.authors.totalCount !== 1 || commit.parents.totalCount !== 1) {
    problems.push("need one single-author, non-merge commit")
  }
  if (p.isInMergeQueue !== false || p.mergeQueueEntry !== null) problems.push("already queued or uncertain; this inspection uses default FIFO order")
  else if (!p.autoMergeRequest?.enabledAt) problems.push("auto-merge is off")
  const url = `https://github.com/${repo}/pull/${number}`
  const status = read(["ouro-pr", "status", url])
  if (status.includes("standing wait:")) problems.push("wait on original")
  else if (!Number.isSafeInteger(p.comments.totalCount) || p.comments.totalCount > 100 ||
           (!p.isInMergeQueue && status.trim() !== `ouro-pr: ${url} is set to merge once green.`)) {
    problems.push("cannot confirm status; check gh ouro-pr status")
  }
  const runs: Runs = JSON.parse(read(["api", `repos/${repo}/commits/${head}/check-runs?filter=latest&per_page=100`]))
  if (!passed(head, commit.statusCheckRollup, runs, rules.required, "pull_request")) problems.push("checks missing, stale or not green")
  const paths = p.files.nodes.map(f => f.path)
  if (!paths.length || !complete(p.files) || p.files.nodes.some(f =>
    !["ADDED", "MODIFIED", "DELETED"].includes(f.changeType) || !f.path ||
    f.path.startsWith(".github/workflows/") || ["package.json", "changelog.json"].includes(f.path))) problems.push("unsupported or incomplete file set")
  const links = p.closingIssuesReferences
  const issues = links.nodes.map(i => i.number)
  const closedIssues = links.nodes.filter(i => i.state === "CLOSED").map(i => i.number)
  const linksVerified = complete(links) && new Set(issues).size === issues.length &&
    links.nodes.every(i => positive(i.number) && i.repository.nameWithOwner === repo && ["OPEN", "CLOSED"].includes(i.state))
  if (!linksVerified) problems.push("check closing issue links")
  return {
    number, head: p.headRefOid, author: p.author.login, state: p.state, position: p.mergeQueueEntry?.position ?? null,
    issues, closedIssues, linksVerified, paths, problems,
  }
}

export function inspectPilot(args: string[], read: Read) {
  const selected = args.map(arg => {
    const [number, head] = arg.split("@")
    return { number: Number(number), head }
  })
  // Five: tooling drain 12-28, scoped pre-queue inspection only; documented before the 10+ jump proposal (#4403 comment 8141708550).
  if (args.length !== 5 || selected.some(({ number, head }, i) =>
    !positive(number) || !sha.test(head) || args[i] !== `${number}@${head}`) ||
    new Set(selected.map(p => p.number)).size !== 5 || new Set(selected.map(p => p.head)).size !== 5) {
    throw new Error("Supply five distinct NUMBER@FULL_HEAD_SHA pairs for pre-queue inspection. No jump or live apply option exists.")
  }
  const rules = protections(read)
  const originals = selected.map(p => inspectOne(read, rules, p))
  for (const p of originals) {
    for (const q of originals) {
      if (p.issues.includes(q.number) || (p !== q && p.issues.some(i => q.issues.includes(i)))) {
        p.problems.push(`ambiguous closing target for #${q.number}`)
      }
      if (p !== q && p.paths.some(a => q.paths.some(b => a === b || a.startsWith(`${b}/`) || b.startsWith(`${a}/`)))) {
        p.problems.push(`path overlap with #${q.number}`)
      }
    }
  }
  if (!isDeepStrictEqual(protections(read), rules)) throw new Error("main or its rules changed; repeat the inspection.")
  return {
    mode: "read-only", repository: repo, ...rules, originals,
    selection: selectionKey(rules.base, originals),
    blockers: [
      "Each worker's agreement must name the exact PR and head; auto-merge is not that agreement.",
      "GitHub cannot enforce an atomic guard on every original head and wait through landing or conditional closure.",
    ],
  }
}

type Inspection = ReturnType<typeof inspectPilot>
type Member = Pick<ReturnType<typeof inspectOne>, "number" | "head" | "author" | "issues">
type Evidence = { head: string; rollup: Rollup; runs: Runs }
type Owner = { number: number; head: string; worker: string }
type Prepared = { repository: string; number: number; head: string; base: string; members: Member[] }

function selectionKey(base: string, members: Member[]): string {
  // Closing links can change without a push. Keep their association with each original.
  return JSON.stringify([repo, base, members.map(m => [m.number, m.head, m.author, m.issues])])
}

// Trusted host records, never CLI inputs. The host must verify the rebased commits on main
// against the original patches, authors and merge-group tree before providing receipts.
export type LiveState = {
  current: Inspection
  owners: Owner[]
  approved: (Owner & { active: boolean; selection: string })[]
  prepared: Prepared | null
  combined: Omit<Prepared, "repository"> & {
    phase: "held" | "queued" | "merged"
    waiting: boolean; checks: Evidence; closingReferences: number[]
  } | null
  group?: Evidence & { repository: string; target: string; base: string; combined: number; combinedHead: string }
  landing?: { main: string; groupHead: string; receipts: (Member & { commit: string })[]; git: (args: string[]) => string }
  delivery: Record<string, "absent" | "present" | "unknown">
  completed: string[]
}

type Step =
  | { kind: "blocked"; reason: string }
  | { kind: "prepare-held"; base: string; members: Member[] }
  | { kind: "notice"; number: number; expectedHead: string; combined: number; head: string; body: string; key: string }
  | { kind: "enqueue" | "withdraw-combined"; number: number; head: string }
  | { kind: "admit-group"; head: string }
  | { kind: "watch" | "complete" }
  | ({ number: number; expectedHead: string; key: string } & (
    | { kind: "comment"; comment: string }
    | { kind: "close-issue"; issue: number }
    | { kind: "close-original" }
  ))

// The decision and its effect must be one transaction, including at the instant of landing.
// GitHub's enqueuePullRequest pins only one head. A client-side reread cannot implement this contract.
type Guard = { transaction: (decide: (current: LiveState) => Step) => Step }

function same(a: Member, b: Member) {
  return a.number === b.number && a.head === b.head && a.author === b.author && isDeepStrictEqual(a.issues, b.issues)
}

function authorized(member: Member, selection: string, { owners, approved }: LiveState) {
  const identified = owners.filter(o => o.number === member.number)
  const grants = approved.filter(a => a.number === member.number)
  return identified.length === 1 && grants.length === 1 && identified[0].head === member.head &&
    identified[0].worker.trim() !== "" && grants[0].worker === identified[0].worker &&
    grants[0].active === true && grants[0].head === member.head && grants[0].selection === selection
}

function onMain(landing: NonNullable<LiveState["landing"]>, base: string, tip: string) {
  const { git, main: landed, groupHead } = landing
  if (!sha.test(tip) || !sha.test(landed) || landed === base ||
      git(["merge-base", base, landed]) !== base || git(["merge-base", landed, tip]) !== landed) return false
  const tree = git(["rev-parse", `${landed}^{tree}`])
  return sha.test(tree) && tree === git(["rev-parse", `${groupHead}^{tree}`])
}

export function advancePilot(selected: Inspection, guard: Guard | null): Step {
  if (!guard) return { kind: "blocked", reason: "No atomic guard for the five heads and waits through landing." }
  return guard.transaction(state => {
    const { current, prepared, combined, group, landing, completed, delivery } = state
    const members = selected.originals.map(({ number, head, author, issues }) => ({ number, head, author, issues }))
    // Never even propose a withdrawal until the observed entry matches the separate creation record.
    if (selected.repository !== repo || current.repository !== repo || selected.selection !== selectionKey(selected.base, members) ||
        (combined === null) !== (prepared === null) ||
        (combined && (!positive(combined.number) || !sha.test(combined.head) ||
          prepared?.repository !== repo || prepared.number !== combined.number || prepared.head !== combined.head ||
          prepared.base !== selected.base || combined.base !== selected.base ||
          !isDeepStrictEqual(prepared.members, members) || !isDeepStrictEqual(combined.members, members) ||
          members.some(m => m.number === combined.number || m.head === combined.head || m.issues.includes(combined.number))))) {
      return { kind: "blocked", reason: "Cannot identify a separate combined pull request." }
    }
    const stop = (reason: string): Step => combined?.phase === "queued"
      ? { kind: "withdraw-combined", number: combined.number, head: combined.head }
      : { kind: "blocked", reason }
    if (!isDeepStrictEqual(current.required, selected.required) ||
        selected.originals.some(p => p.problems.length || p.closedIssues.length) ||
        !members.every(m => authorized(m, selected.selection, state))) return stop("Refresh protection and exact worker agreements.")
    if (combined && (combined.waiting !== false || combined.closingReferences.length)) return stop("The combined entry changed or is held.")

    const merged = combined?.phase === "merged"
    if (!merged && current.base !== selected.base) return stop("Main moved; rebuild on the new base.")
    if (combined && (combined.checks.head !== combined.head ||
        !passed(combined.head, combined.checks.rollup, combined.checks.runs, current.required, "pull_request"))) {
      return stop("Wait for all required checks on this combined head.")
    }
    if (group && (!combined || group.combined !== combined.number || group.combinedHead !== combined.head ||
        group.repository !== repo || group.base !== selected.base || group.target !== "refs/heads/main" ||
        !sha.test(group.head) || group.head === combined.head ||
        !passed(group.head, group.rollup, group.runs, selected.required, "merge_group"))) return stop("Cannot verify this merge group.")
    if (merged && (!landing || !group || landing.groupHead !== group.head || !onMain(landing, selected.base, current.base) ||
        landing.receipts.length !== members.length || new Set(landing.receipts.map(r => r.commit)).size !== members.length ||
        !landing.receipts.every((r, i) => same(members[i], r) && sha.test(r.commit)))) return stop("Verify the protected landing and each receipt.")

    const pending: Step[] = []
    for (const [i, member] of members.entries()) {
      const { number, head, issues } = member
      const latest = current.originals.filter(p => p.number === number)
      const row = latest[0]
      const receipt = merged ? landing?.receipts[i] : undefined
      const key = `${repo}:${number}:${head}:${receipt?.commit}`
      const finished = receipt && completed.includes(`${key}:closed`)
      if (latest.length !== 1 || !same(member, row) || row.position !== null || !row.linksVerified ||
          (finished ? row.state !== "CLOSED" : row.state !== "OPEN" || row.problems.length)) {
        return stop(`Original #${number} changed, entered the queue, or is no longer eligible.`)
      }
      const closed = row.closedIssues
      if (issues.some(issue => closed.includes(issue) !== completed.includes(`${key}:issue:${issue}`)) ||
          (finished && closed.length !== issues.length)) {
        return stop(`Verify issue outcomes for #${number} before continuing.`)
      }
      if (!combined) continue
      const notice = `${repo}:${combined.number}@${combined.head}:${number}@${head}:notice`
      if (delivery[notice] !== "present") {
        if (combined.phase !== "held" || delivery[notice] !== "absent") return stop(`Verify notice delivery on #${number}.`)
        pending.push({ kind: "notice", number, expectedHead: head, combined: combined.number, head: combined.head, key: notice,
          body: `Proposed for #${combined.number} at ${head}. A push or gh ouro-pr wait withdraws this change. This PR keeps its place.\n\n<!-- ${notice} -->` })
      } else if (receipt) {
        const target = { number, expectedHead: head }
        const comment = `${key}:comment`
        if (completed.includes(comment) ? delivery[comment] !== "present" : finished || delivery[comment] !== "absent") {
          return stop(`Verify the receipt comment on #${number}.`)
        }
        if (finished) continue
        if (!completed.includes(comment)) pending.push({ kind: "comment", ...target, key: comment,
          comment: `Landed through #${combined.number} as ${receipt.commit}.\n\n<!-- ${comment} -->` })
        for (const issue of issues) {
          if (!closed.includes(issue)) pending.push({ kind: "close-issue", ...target, key: `${key}:issue:${issue}`, issue })
        }
        pending.push({ kind: "close-original", ...target, key: `${key}:closed` })
      }
    }
    if (!combined) return { kind: "prepare-held", base: selected.base, members }
    if (pending.length) return pending[0]
    if (merged) return { kind: "complete" }
    const { number, head } = combined
    if (combined.phase === "queued") return group ? { kind: "admit-group", head: group.head } : { kind: "watch" }
    return { kind: "enqueue", number, head }
  })
}

function gh(args: string[]) {
  const result = spawnSync("gh", args[0] === "api" ? [...args, "--hostname", "github.com"] : args, { encoding: "utf8" })
  if (result.error) throw result.error
  if (result.status !== 0) {
    throw new Error(`gh ${args[0]} ${args[1]} failed (exit ${result.status}); no plan. Check GitHub access and request limits.`)
  }
  return args[0] === "ouro-pr" ? result.stderr.split("\n").filter(line => line.startsWith("ouro-pr: ")).join("\n") : result.stdout
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    console.log(JSON.stringify(inspectPilot(process.argv.slice(2), gh), null, 2))
  } catch (error) {
    console.error(`Queue pilot stopped: ${String(error)}`)
    process.exitCode = 1
  }
}
