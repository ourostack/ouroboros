// Run from the pinned Desk root. No report file, session, or bundle is passed to Node.
import { readFileSync } from "node:fs"
import { withoutFences } from "./mcp/src/desk/card-text.js"
import { chooseAccount, ghRunner } from "./mcp/src/factory/flush.js"
import { isGeneric, normalizeTitle, rewritePrivate } from "./mcp/src/factory/kaizen-file.js"
import { fileToolIssue, ownedToolFor, OWNED_TOOLS, toolIssueFingerprint } from "./mcp/src/factory/tool-issue-file.js"

const gh = ghRunner()
let token
// What the last call GitHub didn't take said: whether it refused this text for good, or a limit
// on the account, and how long it asked to be left alone.
let failed = {}
async function runner(args, options) {
  if (args[0] !== "api") return gh(args, options)
  // Only its headers say how long a refused post should wait. Desk gets the answer without them.
  const posting = args.includes("POST")
  const answer = await gh([...args, ...(posting ? ["--include"] : []), "--hostname", "github.com"], { token, ...options })
  const [, headers, stdout] = (posting && /^(HTTP\/.*?)\r?\n\r?\n(.*)$/su.exec(answer.stdout ?? "")) || [null, "", answer.stdout]
  if (answer.code !== 0) failed = failure(posting, headers, answer.stderr ?? "")
  return { ...answer, stdout }
}

function failure(posting, headers, stderr) {
  const status = Number(/\(HTTP (\d{3})\)/u.exec(stderr)?.[1])
  // The repository takes no issues. A 422 can mean too many posts, and Desk has checked the text.
  if (posting && status === 410) return { final: true }
  if (status !== 429 && !(status === 403 && (/rate limit/iu.test(stderr) || /^retry-after:/imu.test(headers)))) return {}
  const header = name => Number(new RegExp(`^${name}: *(\\d+)`, "imu").exec(headers)?.[1] ?? NaN)
  const wait = header("retry-after") * 1000 || (header("x-ratelimit-remaining") === 0 ? header("x-ratelimit-reset") * 1000 - Date.now() : 0)
  return { limited: true, ...(wait > 0 ? { wait_ms: Math.ceil(wait) } : {}) }
}

// gh's active account may be signed out while another one works. Without one, gh's own stays in use.
async function signIn(repo) {
  const chosen = await chooseAccount({ store: repo, runner })
  if (chosen.result !== "account_found") return
  const auth = await runner(["auth", "token", "--user", chosen.account])
  if (auth.code === 0) token = auth.stdout.trim() || undefined
}
// Trying the same report again can't change this. Any other answer without a link is tried again.
const local = note => ({ result: "not_filed", final: true, note: `Nothing filed publicly. ${note}` })
const unknown = { claim: "unknown", claim_note: "Could not verify the claim. Check the issue before taking it." }

function target(url) {
  const parts = /^https:\/\/github\.com\/([^/]+\/[^/]+)\/issues\/([1-9]\d*)$/u.exec(url)
  if (!parts || !Object.values(OWNED_TOOLS).includes(parts[1])) return null
  return { repo: parts[1], number: parts[2], route: `repos/${parts[1]}/issues/${parts[2]}` }
}

async function read(route, pages = false) {
  const args = ["api", route]
  if (pages) args.push("--paginate", "--slurp")
  const response = await runner(args)
  if (response.code !== 0) throw Object.assign(new Error("GitHub read failed"), { gone: /\(HTTP (404|410)\)/u.test(response.stderr ?? "") })
  const data = JSON.parse(response.stdout)
  if (!pages) return data
  if (!data.length || !data.every(Array.isArray)) throw new Error("Incomplete GitHub listing")
  return data.flat()
}

// gh ouro-pr's claim_lapse_seconds (2026-12-27): a comment does not renew a claim;
// only a later push to an open pull request that references this issue can do that.
const lapse = 7200 * 1000

// Where gh ouro-pr has kept claims since 2026-12-31: a commit each on the issue's own ref, oldest
// first here, in the form GitHub gives comments. "says" has new words for an earlier one and
// "withdraws" takes it back. Only the claim tool writes them, so its marker counts on any line.
async function committed({ repo, number }) {
  const tip = await runner(["api", `repos/${repo}/git/ref/ouro-claims/${number}`])
  if (tip.code !== 0 && /\(HTTP (404|409)\)/u.test(tip.stderr ?? "")) return []
  if (tip.code !== 0) throw new Error("GitHub read failed")
  const { sha } = JSON.parse(tip.stdout).object
  const claims = new Map()
  for (const { sha: id, commit } of (await read(`repos/${repo}/commits?sha=${sha}&per_page=100`, true)).reverse()) {
    const [, does, on, words] = /^ouro-claim (says|withdraws) ([0-9a-f]{40})(?:\n([^]*))?$/u.exec(commit.message) ?? []
    if (!does) claims.set(id, { body: commit.message, created_at: commit.committer.date, git: true })
    else if (does === "withdraws") claims.delete(on)
    else if (claims.has(on)) claims.get(on).body = words ?? ""
  }
  return [...claims.values()]
}

const marker = /^<!-- ouro-claim(-release)?: ([\w.-]+) -->$/u

async function claim({ repo, number, route }) {
  // Who has it can stay unread when the issue itself was read.
  let unsure = unknown
  try {
    const issue = await read(route).catch(error => {
      if (error.gone) return { state: "gone" }
      throw error
    })
    if (issue.state === "gone") return { claim: "gone", claim_note: "GitHub shows no such issue to this account. Check its link." }
    if (issue.state === "closed") return { claim: "closed" }
    if (issue.state !== "open") return unknown
    unsure = { ...unknown, open: true }
    let owner, since
    const said = [...await read(`${route}/comments?per_page=100`, true), ...await committed({ repo, number })]
    for (const comment of said.sort((a, b) => Date.parse(a.created_at) - Date.parse(b.created_at))) {
      const text = withoutFences(comment.body).trimEnd().replace(/\n<!-- ouro-drain-status -->$/u, "").trimEnd()
      const from = /^Taken over by \S+ from ([\w.-]+): /u.exec(text)?.[1]
      const lines = text.split("\n")
      const footer = marker.exec((comment.git ? lines.find(line => marker.test(line)) : lines.at(-1)) ?? "")
      if (!footer) continue
      const [, released, name] = footer
      if (released) {
        if (owner === name) owner = undefined
        continue
      }
      const at = Date.parse(comment.created_at)
      if (!Number.isFinite(at)) return unsure
      if (!owner || owner === name || from === owner || at - since > lapse) {
        owner = name
        since = at
      }
    }
    if (!owner) return { claim: "unclaimed" }
    if (Date.now() - since > lapse) {
      const cites = new RegExp(`(close[sd]?|fix(e[sd])?|resolve[sd]?|refs|relates +to) +#${number}(?!\\d)`, "iu")
      for (const pull of await read(`repos/${repo}/pulls?state=open&per_page=100`, true)) {
        if (!cites.test(pull.body) || !pull.head.repo) continue
        const head = pull.head.repo.full_name
        if (!/^[\w.-]+\/[\w.-]+$/u.test(head)) return unsure
        const ref = encodeURIComponent(`refs/heads/${pull.head.ref}`)
        const activity = await read(`repos/${head}/activity?ref=${ref}&per_page=1`)
        if (!Array.isArray(activity)) return unsure
        if (activity.length) since = Math.max(since, Date.parse(activity[0].timestamp))
      }
      if (!Number.isFinite(since)) return unsure
      if (Date.now() - since > lapse) return { claim: "unclaimed" }
    }
    return { claim: "claimed", claimed_by: owner }
  } catch {
    return unsure
  }
}

// Places on a person's machine that Desk's rewrite leaves in.
const PLACES = [
  /(?<![\w./~}>])\/(?:root|var\/root|mnt|media|run\/media|net|cygdrive)\//u,
  /(?<![\w./:])\/\/[\w.-]+\/[^\s/]/u,
  /\b(?:smb|afp|nfs|cifs|file):\/\//iu,
  /(?<![\w-])-(?:home|root|mnt|media|Volumes)-\w/u,
]
const holdsPrivate = text => !isGeneric(text) || rewritePrivate(text).text !== text || PLACES.some(place => place.test(text))

// Desk's own look finds only issues it labelled, and GitHub drops the label when the account
// can't push to the repository. A person's issue never had one. `desks` is the one Desk finds
// itself and adds the new evidence to; a later try has no link to add it for, so takes it as open.
async function openWithTitle(repo, tool, title, since, previous) {
  const marker = `<!-- desk-tool-issue: ${toolIssueFingerprint(tool, title)} -->`
  const fields = `.[] | select(.pull_request | not) | {number, title, url: .html_url, created_at, marked: ((.body // "") | contains("${marker}")), labelled: any(.labels[]; .name == "tool-friction")}`
  const list = async which => {
    const response = await runner(["api", `repos/${repo}/issues?${which}&per_page=100`, "--paginate", "--jq", fields])
    if (response.code !== 0) throw new Error("GitHub read failed")
    return response.stdout.split("\n").filter(Boolean).map(line => JSON.parse(line))
  }
  if (since !== undefined) {
    // An earlier try may have landed though its answer was lost, and somebody may have fixed it since.
    const sent = (await list(`state=all&since=${new Date(since).toISOString()}`))
      .find(issue => issue.marked && issue.url !== previous && Date.parse(issue.created_at) >= since)
    if (sent) return { open: sent.url }
  }
  const same = (await list("state=open"))
    .filter(issue => issue.marked || normalizeTitle(issue.title) === normalizeTitle(title))
    .sort((a, b) => a.number - b.number)
  const desks = same.find(issue => issue.marked && issue.labelled)?.url
  return since === undefined && desks ? { desks } : { open: same[0]?.url }
}

// The open issue that a closed duplicate points to.
async function covering({ repo, number }) {
  const [owner, name] = repo.split("/")
  const query = `{repository(owner:"${owner}",name:"${name}"){issue(number:${number}){duplicateOf{state url}}}}`
  const response = await runner(["api", "graphql", "-f", `query=${query}`])
  if (response.code !== 0) throw new Error("GitHub read failed")
  const issue = JSON.parse(response.stdout).data.repository.issue.duplicateOf
  return issue?.state === "OPEN" ? issue.url : undefined
}

async function checked(url) {
  const issue = target(url)
  if (!issue) return { url, claim: "gone", claim_note: "Its repository has no queue that this reads. Check its link." }
  let found = await claim(issue)
  if (found.claim === "unknown" || found.claim === "gone") {
    const { open } = found
    await signIn(issue.repo)
    found = await claim(issue)
    if (open && found.claim === "unknown") found = { ...found, open }
  }
  return { url, ...found }
}

async function report({ check, returned, product, title, body, previous, since }) {
  if (check !== undefined) return checked(check)
  if (returned !== undefined) {
    const issue = await checked(returned)
    if (issue.claim !== "closed") return issue
    try {
      const open = await covering(target(returned))
      return target(open) ? await checked(open) : issue
    } catch {
      return { url: returned, ...unknown }
    }
  }
  const tool = ownedToolFor(product)
  if (!tool) return local("No owned queue for this component. Keep it on your desk.")
  if (holdsPrivate(title) || holdsPrivate(body)) return local("Remove private paths, email addresses and credentials from the public text.")
  const repo = OWNED_TOOLS[tool]
  const prior = target(previous)
  if (previous != null && !prior) return local("Check the invalid issue link on this offer before retrying.")
  await signIn(repo)
  if (prior) {
    const issue = await read(prior.route).catch(() => null)
    if (issue?.state === "open") {
      return { result: "known", url: previous, note: "Already linked. No new text sent." }
    }
    if (issue?.state !== "closed") return { result: "unknown", url: previous, ...unknown, ...failed, note: "Could not check the linked issue. No new text sent." }
  }
  // Its link covers nothing any more, whatever comes of this try.
  const ended = prior ? { prior_closed: true } : {}
  let open, desks
  try {
    open = prior && await covering(prior)
    if (open && !target(open)) return local(`The linked issue was closed as a duplicate of ${open}. Read it, and comment there if yours adds something.`)
    if (!open) ({ open, desks } = await openWithTitle(repo, tool, title, since, previous))
  } catch {
    return { result: "not_filed", ...failed, ...ended, note: `Could not read the open issues in ${repo}. Check that gh is signed in.` }
  }
  if (open) {
    return { result: "known", url: open, note: "The issue for this was already there. No new text sent. Read it, and comment there if yours adds something." }
  }
  // Desk can follow a closed duplicate to another repository. Keep the public text
  // in the queue selected for this component, before a comment can be posted.
  const sameQueue = (args, options) => {
    const route = args.find(arg => arg.startsWith("repos/"))
    if (route && route !== `repos/${repo}` && !route.startsWith(`repos/${repo}/`)) {
      throw Object.assign(new Error("Different issue queue"), { code: "different_queue" })
    }
    return runner(args, options)
  }
  const filed = await fileToolIssue(process.env, { tool, title, body, runner: sameQueue })
  if (filed.result === "not_filed") {
    if (filed.reason === "different_queue") return local("The previous issue points to a different repository. Check which team owns the problem.")
    if (["invalid_title", "invalid_body", "not_generic"].includes(filed.reason)) return local(`Revise the public text (${filed.reason}).`)
    if (desks) return { result: "known", url: desks, note: "This issue is already open, but could not be commented on just now. Read it, and comment there if yours adds something." }
    if (filed.reason === "no_suitable_account") return { result: "not_filed", ...ended, note: "Check that gh is signed in with access to the tool's repository." }
    return { result: "unknown", ...failed, ...ended, note: `Desk could not confirm filing (${filed.reason}).${failed.final ? ` Check ${repo} before retrying.` : ""}` }
  }
  const issue = target(filed.url)
  if (issue?.repo !== repo || !["filed", "known"].includes(filed.result)) throw new Error("Invalid filing receipt")
  const receipt = { result: filed.result, url: filed.url }
  if (filed.closest) {
    receipt.closest_issues = filed.closest
    receipt.closest_next = `One of these open issues may already cover it, so read any that looks close. If one is the same problem, comment there with what yours adds, then close yours: gh issue close ${filed.url} --duplicate-of <that issue's link>. If none is, leave yours open.`
  }
  return receipt
}

const input = JSON.parse(readFileSync(0, "utf8"))
process.stdout.write(JSON.stringify(await report(input)))
