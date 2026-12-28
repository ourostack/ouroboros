// Offline rehearsal only. The fixture supplies Git in a disposable repo and complete, same-repository snapshots.
// There is no GitHub client, checkout, ref update or publisher here.
type Checks = {
  head: string
  rollup: string
  checks: { name: string; app: number; head: string; event: string; conclusion: string }[]
}

export type Pull = Checks & {
  number: number
  open: boolean
  draft: boolean
  target: string
  waiting: boolean
  autoMerge: boolean
  position: number | null
  lines: number
  owner: string
  consent: { number: number; owner: string; head: string } | null
  reserved: boolean
  notifiedFor?: { number: number; head: string }
  issues: { type: string; repository: string; number: number }[]
  issueCount: number
}

type Git = (args: string[], author?: Record<string, string>) => string
type Snapshot = { git: Git; repository: string; base: string; pulls: Pull[] }
type Member = {
  number: number
  owner: string
  source: string
  issues: number[]
  commit: string
  delta: string
  author: string
}
type Batch = { repository: string; base: string; head: string; members: Member[] }
type Combined = Checks & { number: number; waiting: boolean }
type CheckedBatch = Batch & { number: number; checkedHead: string }

// Frozen main rules for the fixture (2026-12-28). A live trial would have to read the rules again.
const required = ["coverage", "integration", "package-e2e", "xray", "actions", "rust-v2", "rust-v2-sim", "private-details / guard"]
const oid = (s: string) => /^[0-9a-f]{40}$/.test(s)
const positive = (n: number) => Number.isSafeInteger(n) && n > 0

function green({ head, checks, rollup }: Checks, event: "pull_request" | "merge_group") {
  return oid(head) && rollup === "SUCCESS" && Array.isArray(checks) &&
    checks.every(c => c.head === head && c.event === event &&
      (c.conclusion === "success" || (c.conclusion === "skipped" && !required.includes(c.name)))) &&
    required.every(name => checks.some(c => c.name === name && c.app === 15368 && c.conclusion === "success"))
}

function exclusion(p: Pull, repository: string) {
  if (!positive(p.number) || p.open !== true || p.draft !== false || p.target !== "main") return "not open and ready for main"
  if (p.waiting !== false) return "wait active or unknown"
  if (p.reserved !== false) return "reserved for another batch or unknown"
  if (p.autoMerge !== true && !(p.position !== null && positive(p.position))) return "neither queued nor armed"
  if (!p.owner || p.consent?.number !== p.number || p.consent.owner !== p.owner || p.consent.head !== p.head) {
    return "need owner agreement for this head"
  }
  if (!green(p, "pull_request")) return "checks missing or not green for this head"
  if (!Array.isArray(p.issues) || p.issues.length !== p.issueCount ||
      p.issues.some(i => i.type !== "Issue" || i.repository !== repository || !positive(i.number)) ||
      new Set(p.issues.map(i => i.number)).size !== p.issueCount) return "need complete, distinct issue links"
}

function message(number: number, source: string) {
  return `Apply pull request #${number}\n\nOriginal-head: ${source}`
}

function change(git: Git, parent: string, head: string) {
  // Include both blob IDs, modes and literal paths. A rename claims both names.
  return git(["diff-tree", "--no-renames", "--no-abbrev", "--raw", "-r", "-z", parent, head])
}

function files(delta: string) {
  const fields = delta.split("\0")
  const result = new Map<string, string>()
  for (let i = 0; i < fields.length - 1; i += 2) result.set(fields[i + 1], fields[i])
  return result
}

function replay(git: Git, base: string, tip: string, p: Pull, claimed: string[]): Member | string {
  const [parent, name, email, date, body] = git(["show", "-s", "--format=%P%x00%an%x00%ae%x00%aI%x00%B", p.head]).split("\0")
  if (!oid(parent) || git(["merge-base", base, p.head]) !== parent) return "need one unlanded, non-merge commit"
  if (/^co-authored-by:/im.test(body)) return "keep multiple authors on the original"
  const delta = change(git, parent, p.head)
  if (!delta) return "empty change"
  const paths = [...files(delta).keys()]
  if (paths.some(path => path === "package.json" || path === "changelog.json" || path.startsWith(".github/workflows/"))) {
    return "keep release and workflow edits separate"
  }
  const touched = parent === base ? claimed : claimed.concat([...files(change(git, parent, base)).keys()])
  if (paths.some(a => touched.some(b => a === b || a.startsWith(`${b}/`) || b.startsWith(`${a}/`)))) {
    return "paths overlap main or another change"
  }
  let tree: string
  try {
    tree = git(["merge-tree", "--write-tree", tip, p.head])
  } catch (error) {
    // A directory move can conflict with a new file even when no literal paths overlap.
    if (error instanceof Error && "status" in error && error.status === 1) return "merge conflict; leave this change on its original"
    throw error
  }
  if (change(git, tip, tree) !== delta) return "replay changed the patch"
  const commit = git(["commit-tree", tree, "-p", tip, "-m", message(p.number, p.head)], {
    GIT_AUTHOR_NAME: name, GIT_AUTHOR_EMAIL: email, GIT_AUTHOR_DATE: date,
  })
  return {
    number: p.number, owner: p.owner, source: p.head, issues: p.issues.map(i => i.number),
    commit, delta, author: [name, email, date].join("\0"),
  }
}

export function assemble({ git, repository, base, pulls }: Snapshot) {
  if (!oid(base) || new Set(pulls.map(p => p.number)).size !== pulls.length) throw new Error("Need a base SHA and unique pull requests")
  const members: Member[] = []
  const claimed: string[] = []
  const skipped = new Map<number, string>()
  let head = base
  // 300 lines and 12 changes: Slugger 12-28, prefer the small tail and try a dozen per run (#4403); measured pool, trial size a guess.
  const small = (p: Pull) => Number(p.lines <= 300)
  const candidates = [...pulls].sort((a, b) => small(b) - small(a) || (b.position ?? 0) - (a.position ?? 0))
  for (const p of candidates) {
    const result = exclusion(p, repository) ?? (members.length === 12 ? "batch full" : replay(git, base, head, p, claimed))
    if (typeof result === "string") skipped.set(p.number, result)
    else {
      members.push(result)
      claimed.push(...files(result.delta).keys())
      head = result.commit
    }
  }
  // 30 waiting: Slugger 12-28, when #4403 would repeat the trial; approximate guess, never starts work.
  const aboveRepeatThreshold = pulls.filter(p => p.open && p.target === "main" && p.position !== null && positive(p.position)).length > 30
  return { repository, base, head, members, skipped, aboveRepeatThreshold }
}

function recheck({ pulls, repository }: Snapshot, batch: Batch, combinedNumber: number) {
  const { members, head } = batch
  if (batch.repository !== repository) throw new Error("Wrong repository for this batch")
  for (const m of members) {
    const current = pulls.filter(p => p.number === m.number)
    const p = current[0]
    const reason = p && exclusion(p, repository)
    if (current.length !== 1 || reason || p.head !== m.source || p.owner !== m.owner ||
        p.issues.length !== m.issues.length || p.issues.some((issue, i) => issue.number !== m.issues[i])) {
      throw new Error(`Rebuild without #${m.number}: ${reason || "original or issue links changed"}`)
    }
    if (p.notifiedFor?.head !== head || p.notifiedFor.number !== combinedNumber) {
      throw new Error(`Need a notice on #${m.number} for this combined pull request and head`)
    }
  }
}

export function checkBeforeQueue(snapshot: Snapshot, batch: Batch, combined: Combined): CheckedBatch {
  // 10 changes: Slugger 12-28, minimum for #4403's first protected landing; documented acceptance target.
  if (batch.members.length < 10) throw new Error("Need at least ten changes for the trial; smaller groups are diagnostic")
  if (snapshot.base !== batch.base) throw new Error("Main moved; rebuild on the new base")
  recheck(snapshot, batch, combined.number)
  if (!positive(combined.number) || combined.waiting !== false || combined.head !== batch.head || !green(combined, "pull_request")) {
    throw new Error("Need an unheld combined head with passing checks")
  }
  return { ...batch, number: combined.number, checkedHead: combined.head }
}

export function retryGroups(batch: Batch, failedPull?: number) {
  const numbers = batch.members.map(m => m.number)
  if (numbers.length < 2) return []
  if (failedPull !== undefined && numbers.includes(failedPull)) return [numbers.filter(n => n !== failedPull)]
  const middle = Math.ceil(numbers.length / 2)
  return [numbers.slice(0, middle), numbers.slice(middle)]
}

type Landing = Checks & {
  before: string
  after: string
  merged: boolean
  waiting: boolean
  group: { repository: string; target: string; base: string; head: string; number: number; combinedHead: string }
}

// A REBASE push can include other queue entries. Only credit a unique, intact run of our changes.
export function receipts(snapshot: Snapshot, batch: CheckedBatch, landing: Landing) {
  const { git } = snapshot
  recheck(snapshot, batch, batch.number)
  const { before, after, group } = landing
  if (snapshot.base !== after || git(["rev-parse", "--verify", "refs/heads/main"]) !== after) {
    throw new Error("Refresh main and the original pull requests for this landing")
  }
  if (landing.merged !== true || landing.waiting !== false || group?.repository !== batch.repository ||
      group.target !== "refs/heads/main" || group.base !== before || group.head !== landing.head ||
      group.number !== batch.number || group.combinedHead !== batch.checkedHead || batch.checkedHead !== batch.head ||
      !green(landing, "merge_group") || group.head === batch.checkedHead || !oid(before) || before === after ||
      git(["rev-list", "--count", `${group.head}..${before}`]) !== "0" ||
      git(["rev-parse", `${group.head}^{tree}`]) !== git(["rev-parse", `${after}^{tree}`])) {
    throw new Error("Missing protected landing evidence")
  }
  const fields = git(["log", "--first-parent", "--reverse", "-z", "--format=%H%x00%P%x00%an%x00%ae%x00%aI%x00%B", `${before}..${after}`]).split("\0")
  const rows: string[][] = []
  for (let i = 0; i < fields.length - 1; i += 6) rows.push(fields.slice(i, i + 6))
  if (rows[0]?.[1] !== before) throw new Error("Not a first-parent landing range")
  const net = files(change(git, before, after))
  const indexes = batch.members.map(m => {
    const matches = rows.flatMap(([sha, parent, name, email, date, body], i) =>
      body.trimEnd() === message(m.number, m.source) && [name, email, date].join("\0") === m.author && oid(parent) &&
      change(git, parent, sha) === m.delta && [...files(m.delta)].every(([path, entry]) => net.get(path) === entry) ? [i] : [])
    if (matches.length !== 1) throw new Error(`Cannot uniquely verify #${m.number} on main`)
    return matches[0]
  })
  if (indexes.some((at, i) => at !== indexes[0] + i)) throw new Error("Combined commits are not consecutive in order")
  return batch.members.map(({ number, issues }, i) => {
    const commit = rows[indexes[i]][0]
    return { number, issues, commit, comment: `Pull request #${number} landed through #${batch.number} in ${commit}.` }
  })
}
